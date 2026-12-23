//! Sprite rendering for egui using RotMG game assets.
//!
//! This module provides efficient sprite rendering with:
//! - Texture atlas loading (4 PNG spritesheets)
//! - Sprite cropping via UV coordinates (no pixel copies)
//! - Caching of loaded textures
//! - Glow texture generation with pixel-level manipulation
//! - Embedded overlay sprites (shiny, enchant indicators)
//! - Fallback for missing sprites
//!
//! # Performance
//!
//! The sprite system is optimized for rendering thousands of items:
//! - Atlas textures are loaded once and shared across all items
//! - UV coordinates are used for sub-image rendering (GPU efficient)
//! - Glow textures are generated once and cached
//! - Overlay sprites are embedded in the binary (no external files)
//! - Texture handles are cached globally per egui context

use crate::ui_ext::HoverTooltipExt;
use std::cell::RefCell;
use std::collections::HashMap;
use std::collections::HashSet;
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

#[cfg(feature = "profiling")]
use std::sync::atomic::{AtomicU32, Ordering};

/// Per-frame sprite draw-call counter (only active with `profiling` feature).
#[cfg(feature = "profiling")]
static SPRITE_DRAW_CALLS: AtomicU32 = AtomicU32::new(0);

/// Per-frame outlined-sprite counter (each = 9 draw calls).
#[cfg(feature = "profiling")]
static OUTLINED_SPRITE_COUNT: AtomicU32 = AtomicU32::new(0);

/// Increment the sprite draw-call counter. Called from painter.image() wrappers.
#[cfg(feature = "profiling")]
#[inline]
fn count_draw_call() {
    SPRITE_DRAW_CALLS.fetch_add(1, Ordering::Relaxed);
}

#[cfg(not(feature = "profiling"))]
#[inline(always)]
fn count_draw_call() {}

#[cfg(feature = "profiling")]
#[inline]
fn count_outlined_sprite() {
    OUTLINED_SPRITE_COUNT.fetch_add(1, Ordering::Relaxed);
}

#[cfg(not(feature = "profiling"))]
#[inline(always)]
fn count_outlined_sprite() {}

/// Lighten a color by adding `amount` to each RGB channel (saturating).
#[inline]
fn lighten_color(c: egui::Color32, amount: u8) -> egui::Color32 {
    egui::Color32::from_rgba_premultiplied(
        c.r().saturating_add(amount),
        c.g().saturating_add(amount),
        c.b().saturating_add(amount),
        c.a(),
    )
}

/// Object ids whose display scale should ignore thin edge protrusions (see
/// [`SpriteRenderer::dense_trim_wh`]). Currently only the Plagued Nest portal
/// (17570), whose 2px corner "feet" otherwise cap its scale a step below the
/// visually identical The Nest portal shown beside it in mission objectives.
fn dense_trim_for_scale(item_id: i32) -> bool {
    matches!(item_id, 17570)
}

/// Reset the per-frame draw counter and return (draw_calls, outlined_sprites).
#[cfg(feature = "profiling")]
pub fn take_draw_call_count() -> (u32, u32) {
    (
        SPRITE_DRAW_CALLS.swap(0, Ordering::Relaxed),
        OUTLINED_SPRITE_COUNT.swap(0, Ordering::Relaxed),
    )
}

#[cfg(not(feature = "profiling"))]
#[inline(always)]
#[allow(dead_code)]
pub fn take_draw_call_count() -> (u32, u32) {
    (0, 0)
}

use eframe::egui::{self, Color32, ColorImage, Pos2, Rect, TextureHandle, TextureOptions, Vec2};
use image::{DynamicImage, GenericImageView, ImageReader, Rgba, RgbaImage};
use realmhound_core::assets::{get_asset_manager, RealmEyeDropData};

use crate::rendering::{EmbeddedIcon, ModTierIcon};
use crate::tab_icons::{TabIconSprite, TAB_ICON_SIZE};

// Embedded overlay sprites (compiled into the binary)
const SHINY_SPRITE: &[u8] = include_bytes!("../../assets/Shiny.png");
const ENCHANT_UNCOMMON_SPRITE: &[u8] = include_bytes!("../../assets/Enchants-Uncommon.png");
const ENCHANT_RARE_SPRITE: &[u8] = include_bytes!("../../assets/Enchants-Rare.png");
const ENCHANT_LEGENDARY_SPRITE: &[u8] = include_bytes!("../../assets/Enchants-Legendary.png");
const ENCHANT_DIVINE_SPRITE: &[u8] = include_bytes!("../../assets/Enchants-Divine.png");

/// Key for cached glow textures: (item_id, glow_color_rgb, glow_size)
/// Note: We generate at native sprite resolution and let GPU scale with nearest-neighbor
type GlowCacheKey = (i32, u32, u8, u32); // (item_id, color, glow_size, target_size)

/// Key for cached character glow textures. Includes direction and dyes so a
/// character's silhouette glow never collides with an item glow or another pose.
/// (sprite_id, direction, tex1, tex2, color, glow_size, target_size)
type CharGlowCacheKey = (i32, i32, u32, u32, u32, u8, u32);

/// Glow colour for the "Lone fighter" secret stat (gold, like a Divine weapon).
pub const LONE_FIGHTER_GLOW: Color32 = Color32::from_rgb(255, 215, 0);
/// Glow colour for the "Last hero standing" secret stat (purple, like a
/// Legendary weapon).
pub const LAST_HERO_GLOW: Color32 = Color32::from_rgb(200, 100, 255);
/// Glow colour for the "Most damage taken" secret stat (red).
pub const MOST_DAMAGE_TAKEN_GLOW: Color32 = Color32::from_rgb(255, 60, 60);

/// Cache key for character dye compositing: (sprite_id, direction, tex1, tex2)
type CharDyeCacheKey = (i32, i32, u32, u32);

/// Cached dye-composited sprite (base + mask + color).
/// The GPU slot in `raw_atlas` is allocated lazily only when an un-outlined
/// dyed item is actually drawn; outlined/glow paths only read `image`.
struct DyeCacheEntry {
    slot: Option<AtlasSlot>,
    image: RgbaImage,
    width: u32,
    height: u32,
}

/// Data for a loaded atlas (sent from background thread).
struct LoadedAtlasData {
    atlas_id: u8,
    image: DynamicImage,
    width: u32,
    height: u32,
}

/// Atlas loading state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AtlasLoadState {
    /// Not started
    NotStarted,
    /// Loading in progress
    Loading,
    /// Fully loaded
    Ready,
}

/// What an item unlocks, when it unlocks anything. Drives the tooltip's `OWNED`
/// tag: forge blueprints, skin items and pet stones unlock a *different* object
/// than themselves, so ownership is tested against the target.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Unlocks {
    /// The item unlocks nothing: ownership keys on the item id itself (emotes).
    Nothing,
    /// A forge blueprint; the value is the item id it unlocks.
    ForgeItem(i32),
    /// A skin item or pet stone; the value is the cosmetic object it unlocks,
    /// which is what the account's unlock data lists.
    Cosmetic(i32),
}

/// Account unlock state backing the item tooltip's `OWNED` tag.
///
/// Built from account data: the wardrobe ids char/list lists (skins, emotes)
/// plus unlocks observed live (pet skins), and the two forge blueprint lists.
#[derive(Debug, Clone, Default)]
pub struct OwnedUnlocks {
    /// Wardrobe item ids the account owns (skins, emotes, observed pet skins).
    wardrobe: HashSet<i32>,
    /// Item ids whose forge blueprint is unlocked in the regular forge.
    blueprints_regular: HashSet<i32>,
    /// Item ids whose forge blueprint is unlocked in the seasonal forge.
    blueprints_seasonal: HashSet<i32>,
}

impl OwnedUnlocks {
    /// The tooltip tag state for an item, or `None` when the account does not
    /// own it. `unlocks` says what the item unlocks, when it unlocks anything.
    ///
    /// `Some(false)` is the gold pill: a blueprint unlocked in the regular forge
    /// only, or an owned skin / emote / pet skin (the wardrobe families make no
    /// seasonal distinction). `Some(true)` is the green pill: a blueprint that is
    /// also unlocked in the seasonal forge, i.e. owned in both.
    fn tag(&self, item_id: i32, unlocks: Unlocks) -> Option<bool> {
        match unlocks {
            // The forge lists unlocked items, so a blueprint is matched through
            // its target.
            Unlocks::ForgeItem(unlocked) => {
                if self.blueprints_seasonal.contains(&unlocked) {
                    return Some(true);
                }
                self.blueprints_regular.contains(&unlocked).then_some(false)
            }
            // A pet stone or skin item and the cosmetic it unlocks key on the
            // unlocked object; the set holds skins, emotes and pet skins alike.
            Unlocks::Cosmetic(target) => self.wardrobe.contains(&target).then_some(false),
            Unlocks::Nothing => self.wardrobe.contains(&item_id).then_some(false),
        }
    }

    /// Rebuild from account data.
    fn from_account_data(account_data: &realmhound_core::vault::AccountData) -> Self {
        let mut wardrobe: HashSet<i32> = account_data.owned_wardrobe_ids.iter().copied().collect();
        // A pet wearing a pet skin proves the account owns it. The pet-skin list
        // itself comes from `account/getOwnedPetSkins` (char/list carries none),
        // so this catches skins worn before that list was fetched.
        for pet in account_data
            .characters
            .regular_pets
            .values()
            .chain(account_data.characters.seasonal_pets.values())
        {
            if pet.skin > 0 {
                wardrobe.insert(pet.skin);
            }
        }
        Self {
            wardrobe,
            blueprints_regular: account_data
                .unlocked_blueprints_regular
                .iter()
                .copied()
                .collect(),
            blueprints_seasonal: account_data
                .unlocked_blueprints_seasonal
                .iter()
                .copied()
                .collect(),
        }
    }
}

/// Build the enchant-slot buffer a tile/tooltip renderer expects: filled
/// enchant IDs first, then `-1` for each empty (unlocked) slot and `-2` for
/// each locked slot, capped at four. Empty-but-slotted items therefore keep
/// their rarity gem and show `<empty>` in the tooltip.
pub(crate) fn enchant_slot_buffer(filled: &[u16], empty: u8, locked: u8) -> ([i32; 4], usize) {
    let mut buf = [0i32; 4];
    let mut len = 0usize;
    for &id in filled {
        if len < 4 {
            buf[len] = id as i32;
            len += 1;
        }
    }
    for _ in 0..empty {
        if len < 4 {
            buf[len] = -1;
            len += 1;
        }
    }
    for _ in 0..locked {
        if len < 4 {
            buf[len] = -2;
            len += 1;
        }
    }
    (buf, len)
}

/// Entry for multi-pass batched item slot rendering (`paint_batched_slots`),
/// grouping shapes by texture to minimize GPU draw-call batch breaks.
pub struct BatchedSlot {
    pub rect: Rect,
    pub response: egui::Response,
    pub item_id: i32,
    pub enchant_buf: [i32; 4],
    pub enchant_count: usize,
    pub size: f32,
    pub highlight: bool,
    pub clickable: bool,
    pub dim: bool,
    /// Optional totals count overlay (`Some((count, is_active))`).
    pub totals_count: Option<(u32, bool)>,
}

/// Slot inside a [`DynamicAtlas`] page.
#[derive(Clone, Copy)]
struct AtlasSlot {
    page_idx: u16,
    uv: Rect,
    size: [usize; 2],
}

struct DynamicAtlasPage {
    texture: TextureHandle,
    cursor_x: usize,
    cursor_y: usize,
    shelf_h: usize,
}

/// Shelf-packed runtime GPU texture atlas that uploads newly baked sprites via
/// `TextureHandle::set_partial`, avoiding per-item OpenGL texture proliferation.
struct DynamicAtlas {
    name_prefix: &'static str,
    options: TextureOptions,
    page_size: usize,
    /// When true, extrude a 1px edge-clamped border around each inserted image
    /// so `LINEAR` filtering reproduces `GL_CLAMP_TO_EDGE` without bleeding
    /// into transparent gutters.
    extrude_edges: bool,
    pages: Vec<DynamicAtlasPage>,
}

impl DynamicAtlas {
    const GUTTER: usize = 1;

    fn new(name_prefix: &'static str, options: TextureOptions, page_size: usize) -> Self {
        Self {
            name_prefix,
            options,
            page_size,
            extrude_edges: false,
            pages: Vec::new(),
        }
    }

    fn new_extruded(name_prefix: &'static str, options: TextureOptions, page_size: usize) -> Self {
        Self {
            name_prefix,
            options,
            page_size,
            extrude_edges: true,
            pages: Vec::new(),
        }
    }

    fn page_count(&self) -> usize {
        self.pages.len()
    }

    fn clear(&mut self) {
        self.pages.clear();
    }

    fn extrude_image(image: ColorImage) -> ColorImage {
        let [w, h] = image.size;
        let ew = w + 2;
        let eh = h + 2;
        let mut pixels = vec![Color32::TRANSPARENT; ew * eh];
        if w > 0 && h > 0 {
            for y in 0..h {
                let src_row = &image.pixels[y * w..(y + 1) * w];
                let dst_row = &mut pixels[(y + 1) * ew + 1..(y + 1) * ew + 1 + w];
                dst_row.copy_from_slice(src_row);
                pixels[(y + 1) * ew] = src_row[0];
                pixels[(y + 1) * ew + w + 1] = src_row[w - 1];
            }
            // Top & bottom extruded rows (including 4 corners)
            let top_src = pixels[ew..2 * ew].to_vec();
            pixels[0..ew].copy_from_slice(&top_src);
            let bot_src = pixels[h * ew..(h + 1) * ew].to_vec();
            pixels[(h + 1) * ew..(h + 2) * ew].copy_from_slice(&bot_src);
        }
        ColorImage {
            size: [ew, eh],
            source_size: egui::vec2(ew as f32, eh as f32),
            pixels,
        }
    }

    fn insert(&mut self, ctx: &egui::Context, image: ColorImage) -> AtlasSlot {
        let [orig_w, orig_h] = image.size;
        let (upload_img, inset) = if self.extrude_edges {
            (Self::extrude_image(image), 1usize)
        } else {
            (image, 0usize)
        };
        let [w, h] = upload_img.size;
        let pad_w = w + Self::GUTTER;
        let pad_h = h + Self::GUTTER;

        let mut chosen: Option<(usize, usize, usize)> = None;
        if let Some(last_idx) = self.pages.len().checked_sub(1) {
            if let Some((x, y)) =
                Self::try_alloc(&mut self.pages[last_idx], self.page_size, pad_w, pad_h)
            {
                chosen = Some((last_idx, x, y));
            }
        }

        let (page_idx, x, y) = match chosen {
            Some(pos) => pos,
            None => {
                let side = self
                    .page_size
                    .max(pad_w + Self::GUTTER)
                    .max(pad_h + Self::GUTTER);
                let idx = self.pages.len();
                let blank = ColorImage::new([side, side], vec![Color32::TRANSPARENT; side * side]);
                let texture = ctx.load_texture(
                    format!("{}_p{}", self.name_prefix, idx),
                    blank,
                    self.options,
                );
                let mut page = DynamicAtlasPage {
                    texture,
                    cursor_x: Self::GUTTER,
                    cursor_y: Self::GUTTER,
                    shelf_h: 0,
                };
                let (x, y) = Self::try_alloc(&mut page, side, pad_w, pad_h)
                    .expect("fresh atlas page must fit sprite");
                self.pages.push(page);
                (idx, x, y)
            }
        };

        let page = &mut self.pages[page_idx];
        let [pw, ph] = page.texture.size();
        page.texture.set_partial([x, y], upload_img, self.options);

        let uv_x = x + inset;
        let uv_y = y + inset;
        let uv = Rect::from_min_max(
            Pos2::new(uv_x as f32 / pw as f32, uv_y as f32 / ph as f32),
            Pos2::new(
                (uv_x + orig_w) as f32 / pw as f32,
                (uv_y + orig_h) as f32 / ph as f32,
            ),
        );
        AtlasSlot {
            page_idx: page_idx as u16,
            uv,
            size: [orig_w, orig_h],
        }
    }

    fn try_alloc(
        page: &mut DynamicAtlasPage,
        page_size: usize,
        pad_w: usize,
        pad_h: usize,
    ) -> Option<(usize, usize)> {
        if page.cursor_x + pad_w <= page_size && page.cursor_y + pad_h <= page_size {
            let x = page.cursor_x;
            let y = page.cursor_y;
            page.cursor_x += pad_w;
            page.shelf_h = page.shelf_h.max(pad_h);
            return Some((x, y));
        }
        let next_y = page.cursor_y + page.shelf_h;
        if Self::GUTTER + pad_w <= page_size && next_y + pad_h <= page_size {
            page.cursor_x = Self::GUTTER + pad_w;
            page.cursor_y = next_y;
            page.shelf_h = pad_h;
            return Some((Self::GUTTER, next_y));
        }
        None
    }

    #[inline]
    fn texture_id(&self, slot: AtlasSlot) -> egui::TextureId {
        self.pages[slot.page_idx as usize].texture.id()
    }
}

/// On-demand cache for raw (un-outlined) sprite regions AND NEAREST embedded
/// overlays (shiny, enchant gems, `EmbeddedIcon`) packed into a single NEAREST
/// `DynamicAtlas`. Sharing one atlas collapses `paint_batched_slots` Pass 4
/// (shiny) + Pass 5 (blueprint unlock) + Pass 6 (enchant gems) into 1 draw call.
struct RawSpriteCache {
    atlas: DynamicAtlas,
    slots: HashMap<(u8, i32, i32, i32, i32), AtlasSlot>,
    embedded_icons: HashMap<EmbeddedIcon, AtlasSlot>,
    failed_embedded: HashSet<EmbeddedIcon>,
    shiny_slot: Option<AtlasSlot>,
    shiny_failed: bool,
    enchant_slots: [Option<AtlasSlot>; 4],
    enchant_failed: [bool; 4],
}

/// On-demand cache for LINEAR-filtered embedded overlays (`ModTierIcon` and
/// smooth enchant badges), packed into an edge-extruded LINEAR `DynamicAtlas`.
struct LinearOverlayCache {
    atlas: DynamicAtlas,
    modifier_icons: HashMap<ModTierIcon, AtlasSlot>,
    failed_modifiers: HashSet<ModTierIcon>,
    enchant_smooth: [Option<AtlasSlot>; 4],
    enchant_smooth_failed: [bool; 4],
}

/// Idle timeout before CPU-only `characters_masks.png` (atlas 3) is evicted
/// from `atlas_images`.
const MASK_IDLE_EVICT: Duration = Duration::from_secs(15);

/// Idle timeout before primary CPU atlases (`characters`, `mapObjects`,
/// `groundTiles`) are evicted from `atlas_images` to reclaim ~256 MiB RSS.
/// Already-baked GPU sprites remain resident in `outlined_atlas` / `raw_atlas`;
/// any newly encountered sprite triggers an async background reload.
const PRIMARY_ATLAS_IDLE_EVICT: Duration = Duration::from_secs(60);

/// Default 512x512 GPU page cap per resettable per-player character atlas pool
/// (2 pages = 2 MiB VRAM). If a single visible frame requires more pages, the
/// cap adapts up to [`MAX_CHAR_ATLAS_PAGES_HARD`] so active views never thrash.
const MAX_CHAR_ATLAS_PAGES: usize = 2;

/// Hard upper bound on adaptive per-player character atlas pages (16 MiB VRAM).
const MAX_CHAR_ATLAS_PAGES_HARD: usize = 16;

/// Sprite renderer for drawing item sprites in egui.
pub struct SpriteRenderer {
    /// On-demand raw sprite + NEAREST overlay cache
    raw_atlas: RefCell<RawSpriteCache>,
    /// On-demand LINEAR overlay cache (modifier icons + smooth enchant badges)
    linear_overlay_atlas: RefCell<LinearOverlayCache>,
    /// Atlas dimensions
    atlas_dimensions: HashMap<u8, (u32, u32)>,
    /// Atlas images (CPU-side source sheets; all idle-evicted after timeout)
    atlas_images: HashMap<u8, DynamicImage>,
    /// Last access timestamp per CPU atlas ID (for generalized idle eviction).
    atlas_last_used: RefCell<HashMap<u8, Instant>>,
    /// In-flight on-demand background reloads keyed by atlas ID.
    atlas_reload_rx: RefCell<HashMap<u8, mpsc::Receiver<LoadedAtlasData>>>,
    /// Atlas IDs whose on-demand reload failed/missing, preventing retry loops.
    atlas_reload_failed: RefCell<HashSet<u8>>,
    /// Atlas loading state
    load_state: AtlasLoadState,
    /// Receiver for loaded atlas data from background thread
    atlas_rx: Option<mpsc::Receiver<LoadedAtlasData>>,
    /// Number of atlases expected to load
    atlases_pending: usize,
    /// Cache for generated glow textures packed into `glow_atlas`
    glow_cache: HashMap<GlowCacheKey, AtlasSlot>,
    /// Dynamic shelf-packed LINEAR atlas for item glow halos
    glow_atlas: DynamicAtlas,
    /// Cache for generated character silhouette glow textures packed into `char_glow_atlas`.
    char_glow_cache: HashMap<CharGlowCacheKey, AtlasSlot>,
    /// Resettable 512x512 LINEAR atlas for per-player character glow halos.
    char_glow_atlas: DynamicAtlas,
    /// Cache for dye-composited sprites: item_id -> composited image + lazy atlas slot
    dye_cache: HashMap<i32, DyeCacheEntry>,
    /// Negative cache of item IDs verified to have no dye mask in AssetManager.
    non_dye_ids: HashSet<i32>,
    /// Cache for character dye-composited sprites: (sprite_id, direction, tex1, tex2) -> image
    char_dye_cache: HashMap<CharDyeCacheKey, RgbaImage>,
    /// Baked outlined sprites packed into `outlined_atlas`. Keyed by (item_id, scale).
    outlined_cache: HashMap<(i32, u32), AtlasSlot>,
    /// Dynamic shelf-packed NEAREST atlas for baked outlined static sprites.
    outlined_atlas: DynamicAtlas,
    /// Resettable 512x512 NEAREST atlas for per-player directional character sprites.
    char_outlined_atlas: DynamicAtlas,
    /// Monotonic frame counter bumped in `poll_atlas_loading` to detect
    /// single-frame working sets that exceed the default character atlas cap.
    frame_seq: u64,
    /// Adaptive page cap for `char_outlined_atlas` (starts at `MAX_CHAR_ATLAS_PAGES`).
    char_outlined_page_cap: usize,
    /// `frame_seq` of the last `char_outlined_atlas` reset.
    char_outlined_reset_frame: u64,
    /// Adaptive page cap for `char_glow_atlas` (starts at `MAX_CHAR_ATLAS_PAGES`).
    char_glow_page_cap: usize,
    /// `frame_seq` of the last `char_glow_atlas` reset.
    char_glow_reset_frame: u64,
    /// Baked outlined direction-aware sprites packed into `char_outlined_atlas`.
    outlined_dir_cache: HashMap<(i32, i32, u32, u32, u32), AtlasSlot>,
    /// Baked colour-outlined direction-aware sprites packed into `char_outlined_atlas`.
    outlined_dir_glow_cache: HashMap<(i32, i32, u32, u32, u32, u32), AtlasSlot>,
    /// Baked outlined embedded icons packed into `outlined_atlas`.
    outlined_embedded_cache: HashMap<(EmbeddedIcon, u32, u32), AtlasSlot>,
    /// Baked outlined sheet sprites packed into `outlined_atlas`.
    outlined_sheet_cache: HashMap<(&'static str, i32, u32), AtlasSlot>,
    /// Baked outlined full-cell sprites packed into `outlined_atlas`.
    outlined_full_cache: HashMap<(i32, u32), AtlasSlot>,
    /// Baked outlined fit-resized sprites packed into `outlined_atlas`.
    outlined_fit_cache: HashMap<(i32, u32, u32), AtlasSlot>,
    /// Owned-item rarity breakdown: item_id -> count owned per enchant-slot
    /// rarity (index 0 = Common .. 4 = Divine). Refreshed from account data.
    owned_rarities: HashMap<i32, [u32; 5]>,
    /// When true, item tooltips omit the "Owned rarity" section. Set by views
    /// that show other players' gear (e.g. Combat History), where the app-user's
    /// own collection counts are irrelevant. This is about *equipment rarity*
    /// counts only: the `OWNED` cosmetic/blueprint tag is unrelated and always
    /// shows.
    hide_owned_rarity: bool,
    /// Epoch the `owned_rarities` map was built from: `(account generation,
    /// character-view generation, vault-view generation)`. Live character
    /// inventory changes advance only the character-view generation (they do
    /// not bump the account generation), so all three must key the cache.
    owned_rarities_epoch: (u64, u64, u64),
    /// Account unlock state behind the tooltip's `OWNED` tag.
    owned_unlocks: OwnedUnlocks,
    /// Account generation the `owned_unlocks` snapshot was built from.
    owned_unlocks_generation: u64,
    /// Per-item content-centering offset in native sprite pixels
    /// (`frame_center - content_center`). Sprites are stored in fixed frames
    /// with visible pixels sometimes off-center (e.g. rings); this shifts them
    /// so the visible content centers in its cell, matching the in-game look.
    content_offsets: HashMap<i32, egui::Vec2>,
    /// Per-sprite-region opaque bounding box `(x, y, w, h)` within the atlas,
    /// used to trim fully-transparent padding so padded sprites render tight and
    /// centered. Keyed by the untrimmed atlas region.
    trim_cache: HashMap<(u8, i32, i32, i32, i32), (i32, i32, i32, i32)>,
    /// Cached dense-trimmed `(w, h)` for allowlisted sprites (e.g. Plagued Nest
    /// portal) so scale stays stable after CPU atlas idle eviction.
    dense_trim_cache: HashMap<(u8, i32, i32, i32, i32, u32), (i32, i32)>,
    /// Full `CollectionIcon` sprite sheet (streamed from the game as a single
    /// PNG), used to draw forge/tooltip category icons by frame index. Loaded
    /// in `load_overlay_sprites`; `None` if the sheet is missing.
    collection_icon_texture: Option<TextureHandle>,
    /// Pixel dimensions of the loaded `CollectionIcon` sheet, for grid math.
    collection_icon_dims: (u32, u32),
    /// Set once a `CollectionIcon.png` decode fails, to avoid reopening and
    /// warning about a corrupt file every frame. Cleared only by a new renderer
    /// (app restart) or re-extraction producing a valid file next launch.
    collection_icon_failed: bool,
    /// How tab/sub-tab headers display their icon and text. Applied from
    /// [`AppearanceSettings`] on startup and whenever the setting changes.
    tab_label_mode: realmhound_core::settings::TabLabelMode,
    /// Whether tab/sub-tab headers show hover tooltips.
    tab_tooltips: bool,
}

impl Default for SpriteRenderer {
    fn default() -> Self {
        Self::new()
    }
}

impl SpriteRenderer {
    /// Create a new sprite renderer.
    pub fn new() -> Self {
        Self {
            raw_atlas: RefCell::new(RawSpriteCache {
                atlas: DynamicAtlas::new("raw_atlas", TextureOptions::NEAREST, 1024),
                slots: HashMap::new(),
                embedded_icons: HashMap::new(),
                failed_embedded: HashSet::new(),
                shiny_slot: None,
                shiny_failed: false,
                enchant_slots: [None, None, None, None],
                enchant_failed: [false; 4],
            }),
            linear_overlay_atlas: RefCell::new(LinearOverlayCache {
                atlas: DynamicAtlas::new_extruded("overlay_linear", TextureOptions::LINEAR, 512),
                modifier_icons: HashMap::new(),
                failed_modifiers: HashSet::new(),
                enchant_smooth: [None, None, None, None],
                enchant_smooth_failed: [false; 4],
            }),
            atlas_dimensions: HashMap::new(),
            atlas_images: HashMap::new(),
            atlas_last_used: RefCell::new(HashMap::new()),
            atlas_reload_rx: RefCell::new(HashMap::new()),
            atlas_reload_failed: RefCell::new(HashSet::new()),
            load_state: AtlasLoadState::NotStarted,
            atlas_rx: None,
            atlases_pending: 0,
            glow_cache: HashMap::new(),
            glow_atlas: DynamicAtlas::new("glow_atlas", TextureOptions::LINEAR, 1024),
            char_glow_cache: HashMap::new(),
            char_glow_atlas: DynamicAtlas::new_extruded(
                "char_glow_atlas",
                TextureOptions::LINEAR,
                512,
            ),
            dye_cache: HashMap::new(),
            non_dye_ids: HashSet::new(),
            char_dye_cache: HashMap::new(),
            outlined_cache: HashMap::new(),
            outlined_atlas: DynamicAtlas::new("outlined_atlas", TextureOptions::NEAREST, 1024),
            char_outlined_atlas: DynamicAtlas::new(
                "char_outlined_atlas",
                TextureOptions::NEAREST,
                512,
            ),
            frame_seq: 0,
            char_outlined_page_cap: MAX_CHAR_ATLAS_PAGES,
            char_outlined_reset_frame: 0,
            char_glow_page_cap: MAX_CHAR_ATLAS_PAGES,
            char_glow_reset_frame: 0,
            outlined_dir_cache: HashMap::new(),
            outlined_dir_glow_cache: HashMap::new(),
            outlined_embedded_cache: HashMap::new(),
            outlined_sheet_cache: HashMap::new(),
            outlined_full_cache: HashMap::new(),
            outlined_fit_cache: HashMap::new(),
            owned_rarities: HashMap::new(),
            hide_owned_rarity: false,
            owned_rarities_epoch: (u64::MAX, u64::MAX, u64::MAX),
            owned_unlocks: OwnedUnlocks::default(),
            owned_unlocks_generation: u64::MAX,
            content_offsets: HashMap::new(),
            trim_cache: HashMap::new(),
            dense_trim_cache: HashMap::new(),
            collection_icon_texture: None,
            collection_icon_dims: (0, 0),
            collection_icon_failed: false,
            tab_label_mode: realmhound_core::settings::TabLabelMode::default(),
            tab_tooltips: true,
        }
    }

    /// Load the extracted `CollectionIcon.png` sheet once available.
    ///
    /// Embedded icons, modifier icons, shiny, and enchant overlays are decoded
    /// lazily on first draw into `raw_atlas` / `linear_overlay_atlas`, avoiding
    /// frame-1 decode stalls and ~200 standalone GL textures.
    pub fn load_overlay_sprites(&mut self, ctx: &egui::Context) {
        if self.collection_icon_texture.is_some() || self.collection_icon_failed {
            return;
        }

        if let Some(dir) = get_asset_manager().assets_dir() {
            let path = dir.join("sprites").join("CollectionIcon.png");
            if path.exists() {
                match image::open(&path) {
                    Ok(image) => {
                        let rgba = image.to_rgba8();
                        let (w, h) = rgba.dimensions();
                        let color_image = ColorImage::from_rgba_unmultiplied(
                            [w as usize, h as usize],
                            rgba.as_raw(),
                        );
                        self.collection_icon_texture = Some(ctx.load_texture(
                            "collection_icon_sheet",
                            color_image,
                            TextureOptions::NEAREST,
                        ));
                        self.collection_icon_dims = (w, h);
                        tracing::debug!("[ASSETS] Loaded CollectionIcon sheet ({}x{})", w, h);
                    }
                    Err(e) => {
                        tracing::warn!("[ASSETS] Failed to load CollectionIcon.png: {}", e);
                        self.collection_icon_failed = true;
                    }
                }
            }
        }
    }

    fn ensure_embedded_icon(
        &self,
        ctx: &egui::Context,
        icon: EmbeddedIcon,
    ) -> Option<(egui::TextureId, AtlasSlot)> {
        {
            let cache = self.raw_atlas.borrow();
            if let Some(&slot) = cache.embedded_icons.get(&icon) {
                return Some((cache.atlas.texture_id(slot), slot));
            }
            if cache.failed_embedded.contains(&icon) {
                return None;
            }
        }
        let Ok(image) = image::load_from_memory(icon.bytes()) else {
            tracing::warn!(
                "[ASSETS] Failed to decode embedded icon {}",
                icon.texture_name()
            );
            self.raw_atlas.borrow_mut().failed_embedded.insert(icon);
            return None;
        };
        let rgba = image.to_rgba8();
        let (w, h) = rgba.dimensions();
        let color_image =
            ColorImage::from_rgba_unmultiplied([w as usize, h as usize], rgba.as_raw());
        let mut cache = self.raw_atlas.borrow_mut();
        let slot = cache.atlas.insert(ctx, color_image);
        let tex_id = cache.atlas.texture_id(slot);
        cache.embedded_icons.insert(icon, slot);
        Some((tex_id, slot))
    }

    fn ensure_modifier_icon(
        &self,
        ctx: &egui::Context,
        icon: ModTierIcon,
    ) -> Option<(egui::TextureId, AtlasSlot)> {
        {
            let cache = self.linear_overlay_atlas.borrow();
            if let Some(&slot) = cache.modifier_icons.get(&icon) {
                return Some((cache.atlas.texture_id(slot), slot));
            }
            if cache.failed_modifiers.contains(&icon) {
                return None;
            }
        }
        let Ok(image) = image::load_from_memory(icon.bytes()) else {
            tracing::warn!("[ASSETS] Failed to decode modifier icon {:?}", icon);
            self.linear_overlay_atlas
                .borrow_mut()
                .failed_modifiers
                .insert(icon);
            return None;
        };
        let rgba = image.to_rgba8();
        let (w, h) = rgba.dimensions();
        let color_image =
            ColorImage::from_rgba_unmultiplied([w as usize, h as usize], rgba.as_raw());
        let mut cache = self.linear_overlay_atlas.borrow_mut();
        let slot = cache.atlas.insert(ctx, color_image);
        let tex_id = cache.atlas.texture_id(slot);
        cache.modifier_icons.insert(icon, slot);
        Some((tex_id, slot))
    }

    fn ensure_shiny_slot(&self, ctx: &egui::Context) -> Option<(egui::TextureId, AtlasSlot)> {
        {
            let cache = self.raw_atlas.borrow();
            if let Some(slot) = cache.shiny_slot {
                return Some((cache.atlas.texture_id(slot), slot));
            }
            if cache.shiny_failed {
                return None;
            }
        }
        let Ok(image) = image::load_from_memory(SHINY_SPRITE) else {
            tracing::warn!("[ASSETS] Failed to decode embedded Shiny.png");
            self.raw_atlas.borrow_mut().shiny_failed = true;
            return None;
        };
        let rgba = image.to_rgba8();
        let (w, h) = rgba.dimensions();
        let color_image =
            ColorImage::from_rgba_unmultiplied([w as usize, h as usize], rgba.as_raw());
        let mut cache = self.raw_atlas.borrow_mut();
        let slot = cache.atlas.insert(ctx, color_image);
        let tex_id = cache.atlas.texture_id(slot);
        cache.shiny_slot = Some(slot);
        Some((tex_id, slot))
    }

    fn enchant_sprite_bytes(tier_idx: usize) -> Option<&'static [u8]> {
        match tier_idx {
            0 => Some(ENCHANT_UNCOMMON_SPRITE),
            1 => Some(ENCHANT_RARE_SPRITE),
            2 => Some(ENCHANT_LEGENDARY_SPRITE),
            3 => Some(ENCHANT_DIVINE_SPRITE),
            _ => None,
        }
    }

    fn ensure_enchant_slot(
        &self,
        ctx: &egui::Context,
        tier_idx: usize,
    ) -> Option<(egui::TextureId, AtlasSlot)> {
        let bytes = Self::enchant_sprite_bytes(tier_idx)?;
        {
            let cache = self.raw_atlas.borrow();
            if let Some(slot) = cache.enchant_slots[tier_idx] {
                return Some((cache.atlas.texture_id(slot), slot));
            }
            if cache.enchant_failed[tier_idx] {
                return None;
            }
        }
        let Ok(image) = image::load_from_memory(bytes) else {
            self.raw_atlas.borrow_mut().enchant_failed[tier_idx] = true;
            return None;
        };
        let rgba = image.to_rgba8();
        let (w, h) = rgba.dimensions();
        let color_image =
            ColorImage::from_rgba_unmultiplied([w as usize, h as usize], rgba.as_raw());
        let mut cache = self.raw_atlas.borrow_mut();
        let slot = cache.atlas.insert(ctx, color_image);
        let tex_id = cache.atlas.texture_id(slot);
        cache.enchant_slots[tier_idx] = Some(slot);
        Some((tex_id, slot))
    }

    fn ensure_enchant_smooth_slot(
        &self,
        ctx: &egui::Context,
        tier_idx: usize,
    ) -> Option<(egui::TextureId, AtlasSlot)> {
        let bytes = Self::enchant_sprite_bytes(tier_idx)?;
        {
            let cache = self.linear_overlay_atlas.borrow();
            if let Some(slot) = cache.enchant_smooth[tier_idx] {
                return Some((cache.atlas.texture_id(slot), slot));
            }
            if cache.enchant_smooth_failed[tier_idx] {
                return None;
            }
        }
        let Ok(image) = image::load_from_memory(bytes) else {
            self.linear_overlay_atlas.borrow_mut().enchant_smooth_failed[tier_idx] = true;
            return None;
        };
        let rgba = image.to_rgba8();
        let (w, h) = rgba.dimensions();
        let color_image =
            ColorImage::from_rgba_unmultiplied([w as usize, h as usize], rgba.as_raw());
        let mut cache = self.linear_overlay_atlas.borrow_mut();
        let slot = cache.atlas.insert(ctx, color_image);
        let tex_id = cache.atlas.texture_id(slot);
        cache.enchant_smooth[tier_idx] = Some(slot);
        Some((tex_id, slot))
    }

    /// Start loading all atlas textures in the background.
    /// Call this once, then poll with `poll_atlas_loading` each frame.
    pub fn start_atlas_loading(&mut self) {
        if self.load_state != AtlasLoadState::NotStarted {
            return;
        }

        let assets_dir = match get_asset_manager().assets_dir() {
            Some(dir) => dir,
            None => return,
        };

        let (tx, rx) = mpsc::channel();
        self.atlas_rx = Some(rx);
        self.load_state = AtlasLoadState::Loading;
        // Only primary atlases (characters, mapObjects) load at startup;
        // characters_masks and groundTiles are loaded lazily on first use.
        self.atlases_pending = 2;

        // Decode characters.png and mapObjects.png in parallel on 2 threads.
        thread::spawn(move || {
            let atlas_names = [(2u8, "characters"), (4u8, "mapObjects")];
            thread::scope(|s| {
                for (atlas_id, atlas_name) in atlas_names {
                    let tx = tx.clone();
                    let path = assets_dir
                        .join("sprites")
                        .join(format!("{}.png", atlas_name));
                    s.spawn(move || {
                        if !path.exists() {
                            tracing::warn!(
                                "[ASSETS] Atlas file not found: {}",
                                realmhound_core::logging::redact_path(&path)
                            );
                            return;
                        }

                        match ImageReader::open(&path) {
                            Ok(reader) => match reader.decode() {
                                Ok(img) => {
                                    let (width, height) = img.dimensions();
                                    tracing::debug!(
                                        "[ASSETS] Loaded sprite atlas {}: {}x{}",
                                        atlas_name,
                                        width,
                                        height
                                    );
                                    let _ = tx.send(LoadedAtlasData {
                                        atlas_id,
                                        image: img,
                                        width,
                                        height,
                                    });
                                }
                                Err(e) => {
                                    tracing::warn!(
                                        "[ASSETS] Failed to decode atlas {}: {}",
                                        atlas_name,
                                        e
                                    );
                                }
                            },
                            Err(e) => {
                                tracing::warn!(
                                    "[ASSETS] Failed to open atlas {}: {}",
                                    atlas_name,
                                    e
                                );
                            }
                        }
                    });
                }
            });
        });
    }

    fn atlas_name_for_id(atlas_id: u8) -> Option<&'static str> {
        match atlas_id {
            1 => Some("groundTiles"),
            2 => Some("characters"),
            3 => Some("characters_masks"),
            4 => Some("mapObjects"),
            _ => None,
        }
    }

    fn idle_evict_timeout(atlas_id: u8) -> Duration {
        if atlas_id == 3 {
            MASK_IDLE_EVICT
        } else {
            PRIMARY_ATLAS_IDLE_EVICT
        }
    }

    /// Poll for loaded atlas data, handle lazy/on-demand reloads, enforce
    /// frame-boundary VRAM caps on per-player character atlas pools, and evict
    /// idle CPU-side atlases (`characters_masks` after 15s, primary atlases
    /// after 60s).
    pub fn poll_atlas_loading(&mut self, ctx: &egui::Context) -> bool {
        self.frame_seq = self.frame_seq.wrapping_add(1);

        // Enforce frame-boundary VRAM caps on resettable per-player character
        // atlas pools while preserving active visible working sets: if a single
        // frame right after a reset still exceeds the cap, raise the cap to fit
        // that working set (up to MAX_CHAR_ATLAS_PAGES_HARD) instead of
        // thrashing every frame.
        if self.char_outlined_atlas.page_count() > self.char_outlined_page_cap {
            if self.char_outlined_reset_frame != 0
                && self.frame_seq.wrapping_sub(self.char_outlined_reset_frame) <= 1
            {
                self.char_outlined_page_cap = self
                    .char_outlined_atlas
                    .page_count()
                    .min(MAX_CHAR_ATLAS_PAGES_HARD);
            } else {
                self.char_outlined_atlas.clear();
                self.outlined_dir_cache.clear();
                self.outlined_dir_glow_cache.clear();
                self.char_outlined_reset_frame = self.frame_seq;
                self.char_outlined_page_cap = MAX_CHAR_ATLAS_PAGES;
            }
        }
        if self.char_glow_atlas.page_count() > self.char_glow_page_cap {
            if self.char_glow_reset_frame != 0
                && self.frame_seq.wrapping_sub(self.char_glow_reset_frame) <= 1
            {
                self.char_glow_page_cap = self
                    .char_glow_atlas
                    .page_count()
                    .min(MAX_CHAR_ATLAS_PAGES_HARD);
            } else {
                self.char_glow_atlas.clear();
                self.char_glow_cache.clear();
                self.char_glow_reset_frame = self.frame_seq;
                self.char_glow_page_cap = MAX_CHAR_ATLAS_PAGES;
            }
        }

        // Poll all in-flight on-demand background reloads (groundTiles,
        // characters, characters_masks, mapObjects).
        let mut finished_reloads: Vec<u8> = Vec::new();
        let mut failed_reloads: Vec<u8> = Vec::new();
        let mut loaded_data: Vec<LoadedAtlasData> = Vec::new();
        {
            let rxs = self.atlas_reload_rx.borrow();
            for (&atlas_id, rx) in rxs.iter() {
                match rx.try_recv() {
                    Ok(data) => {
                        loaded_data.push(data);
                        finished_reloads.push(atlas_id);
                    }
                    Err(mpsc::TryRecvError::Disconnected) => {
                        failed_reloads.push(atlas_id);
                    }
                    Err(mpsc::TryRecvError::Empty) => {}
                }
            }
        }
        if !finished_reloads.is_empty() || !failed_reloads.is_empty() {
            let mut rxs = self.atlas_reload_rx.borrow_mut();
            let mut failed = self.atlas_reload_failed.borrow_mut();
            for id in finished_reloads {
                rxs.remove(&id);
            }
            for id in failed_reloads {
                rxs.remove(&id);
                failed.insert(id);
            }
        }
        for data in loaded_data {
            self.atlas_dimensions
                .insert(data.atlas_id, (data.width, data.height));
            self.atlas_images.insert(data.atlas_id, data.image);
            self.atlas_last_used
                .borrow_mut()
                .insert(data.atlas_id, Instant::now());
        }

        // Evict idle CPU-side atlas images once past their timeout.
        if self.atlas_rx.is_none()
            && self.load_state != AtlasLoadState::NotStarted
            && !self.atlas_images.is_empty()
        {
            let mut to_evict: Vec<u8> = Vec::new();
            let mut next_wakeup: Option<Duration> = None;
            {
                let last_used = self.atlas_last_used.borrow();
                for &atlas_id in self.atlas_images.keys() {
                    if let Some(&ts) = last_used.get(&atlas_id) {
                        let timeout = Self::idle_evict_timeout(atlas_id);
                        let elapsed = ts.elapsed();
                        if elapsed >= timeout {
                            to_evict.push(atlas_id);
                        } else {
                            let rem = timeout - elapsed;
                            next_wakeup = Some(match next_wakeup {
                                Some(cur) => cur.min(rem),
                                None => rem,
                            });
                        }
                    }
                }
            }
            if !to_evict.is_empty() {
                let mut last_used = self.atlas_last_used.borrow_mut();
                for atlas_id in to_evict {
                    self.atlas_images.remove(&atlas_id);
                    last_used.remove(&atlas_id);
                    tracing::debug!(
                        "[ASSETS] Evicted idle CPU atlas {} ({:?}) from RAM",
                        atlas_id,
                        Self::atlas_name_for_id(atlas_id)
                    );
                }
            }
            if let Some(rem) = next_wakeup {
                ctx.request_repaint_after(rem);
            }
        }

        if self.load_state == AtlasLoadState::Ready {
            return true;
        }

        if self.load_state == AtlasLoadState::NotStarted {
            self.start_atlas_loading();
            return false;
        }

        // Process any loaded atlases from background thread (CPU-only; GPU
        // sprites are cropped on demand into compact DynamicAtlas pages).
        let mut disconnected = false;
        if let Some(rx) = &self.atlas_rx {
            loop {
                match rx.try_recv() {
                    Ok(data) => {
                        self.atlas_dimensions
                            .insert(data.atlas_id, (data.width, data.height));
                        self.atlas_last_used
                            .borrow_mut()
                            .insert(data.atlas_id, Instant::now());
                        self.atlas_images.insert(data.atlas_id, data.image);
                        self.atlases_pending = self.atlases_pending.saturating_sub(1);
                    }
                    Err(mpsc::TryRecvError::Empty) => break,
                    Err(mpsc::TryRecvError::Disconnected) => {
                        disconnected = true;
                        break;
                    }
                }
            }
        }
        if disconnected {
            self.atlases_pending = 0;
            self.atlas_rx = None;
            // Mark any primary atlas that failed/was missing during initial
            // load so `touch_or_request_atlas` won't spin-retry it, and
            // transition to `Ready` so lazy atlases & eviction still function.
            let mut failed = self.atlas_reload_failed.borrow_mut();
            for primary_id in [2u8, 4u8] {
                if !self.atlas_images.contains_key(&primary_id) {
                    failed.insert(primary_id);
                }
            }
            drop(failed);
            self.load_state = AtlasLoadState::Ready;
            return true;
        }

        // Ready once both primary atlases (characters=2, mapObjects=4) are
        // loaded and the loader thread has finished.
        if self.atlases_pending == 0
            && self.atlas_images.contains_key(&2)
            && self.atlas_images.contains_key(&4)
        {
            self.load_state = AtlasLoadState::Ready;
            self.atlas_rx = None;
            return true;
        }

        false
    }

    #[cfg(test)]
    pub(crate) fn evict_all_cpu_atlases_for_bench(&mut self) {
        self.atlas_images.clear();
        self.atlas_last_used.borrow_mut().clear();
    }

    /// Get the display name for an item ID.
    pub fn item_name(&self, item_id: i32) -> Option<String> {
        get_asset_manager().object_name(item_id)
    }

    /// Check if an item is a shiny variant.
    pub fn is_shiny(&self, item_id: i32) -> bool {
        get_asset_manager().is_shiny(item_id)
    }

    /// Toggle whether item tooltips include the "Owned rarity" section (the
    /// app-user's own collection counts). Views that display other players' gear
    /// (Combat History) set this true so those counts don't appear. Cosmetic and
    /// blueprint `OWNED` tags are unaffected.
    pub fn set_hide_owned_rarity(&mut self, hide: bool) {
        self.hide_owned_rarity = hide;
    }

    /// Refresh the account unlock state behind the tooltip's `OWNED` tag: the
    /// wardrobe ids (skins, emotes, pet skins) and both forge blueprint lists.
    /// Skips the rebuild when the account generation is unchanged.
    #[cfg(test)]
    pub fn update_owned_unlocks(&mut self, account_data: &realmhound_core::vault::AccountData) {
        self.update_owned_unlocks_with_gen(account_data, account_data.generation);
    }

    /// Same as [`Self::update_owned_unlocks`], keyed on an explicit unlocks
    /// generation counter so dust/fame/stat ticks do not rebuild the map.
    pub fn update_owned_unlocks_with_gen(
        &mut self,
        account_data: &realmhound_core::vault::AccountData,
        unlocks_gen: u64,
    ) {
        if self.owned_unlocks_generation == unlocks_gen {
            return;
        }
        self.owned_unlocks_generation = unlocks_gen;
        self.owned_unlocks = OwnedUnlocks::from_account_data(account_data);
    }

    /// The `OWNED` tag state for `item_id`, or `None` when the account does not
    /// own it. See [`OwnedUnlocks::tag`] for what the returned flag means.
    fn owned_tag(&self, item_id: i32) -> Option<bool> {
        let asset_mgr = get_asset_manager();
        // A skin item is owned when the skin object it unlocks is, and a pet
        // stone when the pet skin it unlocks is. The items themselves are
        // consumed on use, so their own ids prove nothing.
        if let Some(target) = asset_mgr
            .skin_unlocked_id(item_id)
            .or_else(|| asset_mgr.pet_skin_unlocked_id(item_id))
        {
            return self.owned_unlocks.tag(item_id, Unlocks::Cosmetic(target));
        }
        // A blueprint is owned when the item it unlocks is in a forge list; a
        // blueprint with no known target cannot be matched.
        if asset_mgr.is_blueprint(item_id) {
            let (unlocked, _) = asset_mgr.blueprint_unlocked_item(item_id)?;
            return self
                .owned_unlocks
                .tag(item_id, Unlocks::ForgeItem(unlocked));
        }
        self.owned_unlocks.tag(item_id, Unlocks::Nothing)
    }

    /// Refresh the owned-item rarity breakdown from account data. Counts every
    /// owned copy of each item by its enchant-slot rarity (0 = Common .. 4 =
    /// Divine) across all live and dead characters and both vaults.
    ///
    /// `epoch` must change whenever any counted collection changes: the account
    /// generation alone is not enough, because live character inventory updates
    /// only advance the character-view generation. `vault_view_gen` is included
    /// so a live vault view refresh also invalidates the map.
    pub fn update_owned_rarities(
        &mut self,
        account_data: &realmhound_core::vault::AccountData,
        epoch: (u64, u64, u64),
    ) {
        if self.owned_rarities_epoch == epoch {
            return;
        }
        self.owned_rarities_epoch = epoch;
        self.owned_rarities.clear();

        let mut add = |item_id: i32, enchant_count: usize| {
            if item_id > 0 {
                let slot = enchant_count.min(4);
                self.owned_rarities.entry(item_id).or_insert([0; 5])[slot] += 1;
            }
        };

        for ch in account_data
            .characters
            .characters
            .iter()
            .chain(account_data.characters.get_dead_characters())
        {
            for item in ch
                .equipment
                .iter()
                .chain(ch.inventory.iter())
                .chain(ch.backpack.iter())
                .chain(ch.backpack_ext.iter())
                .chain(ch.belt.iter())
            {
                add(item.item_id, item.total_enchant_slots());
            }
        }
        for vault in [&account_data.regular_vault, &account_data.seasonal_vault] {
            for item in vault
                .vault_items
                .iter()
                .chain(vault.material_items.iter())
                .chain(vault.gift_items.iter())
                .chain(vault.potion_items.iter())
                .chain(vault.spoils_items.iter())
            {
                add(item.item_id, item.total_enchant_slots());
            }
        }
    }

    /// Get the display name for an enchantment type ID.
    pub fn enchant_name(&self, type_id: u16) -> Option<String> {
        get_asset_manager().enchant_name(type_id)
    }

    /// Spawn a one-shot background thread to load a single atlas PNG and wake
    /// `ctx` when done.
    fn spawn_single_atlas_load(
        ctx: egui::Context,
        atlas_id: u8,
        atlas_name: &'static str,
    ) -> Option<mpsc::Receiver<LoadedAtlasData>> {
        let assets_dir = get_asset_manager().assets_dir()?;
        let path = assets_dir
            .join("sprites")
            .join(format!("{}.png", atlas_name));
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || match ImageReader::open(&path) {
            Ok(reader) => match reader.decode() {
                Ok(img) => {
                    let (width, height) = img.dimensions();
                    let _ = tx.send(LoadedAtlasData {
                        atlas_id,
                        image: img,
                        width,
                        height,
                    });
                    ctx.request_repaint();
                }
                Err(e) => {
                    tracing::warn!("[ASSETS] Failed to decode atlas {}: {}", atlas_name, e);
                }
            },
            Err(e) => {
                tracing::warn!("[ASSETS] Failed to open atlas {}: {}", atlas_name, e);
            }
        });
        Some(rx)
    }

    /// Borrow a resident CPU atlas image and refresh its idle-eviction timer.
    /// Centralizes all CPU-sheet reads so active baking always updates
    /// `atlas_last_used` and cannot race with idle eviction.
    #[inline]
    fn get_atlas_image(&self, atlas_id: u8) -> Option<&DynamicImage> {
        let img = self.atlas_images.get(&atlas_id)?;
        self.atlas_last_used
            .borrow_mut()
            .insert(atlas_id, Instant::now());
        Some(img)
    }

    /// Touch `atlas_id`'s idle timestamp if resident, or trigger a one-shot
    /// background reload if `load_state == Ready` and it was evicted / not yet
    /// lazily loaded. Returns `true` iff `atlas_id` is currently resident.
    fn touch_or_request_atlas(&self, ctx: &egui::Context, atlas_id: u8) -> bool {
        if self.atlas_images.contains_key(&atlas_id) {
            self.atlas_last_used
                .borrow_mut()
                .insert(atlas_id, Instant::now());
            return true;
        }
        if self.load_state == AtlasLoadState::Ready
            && !self.atlas_reload_failed.borrow().contains(&atlas_id)
            && !self.atlas_reload_rx.borrow().contains_key(&atlas_id)
        {
            if let Some(name) = Self::atlas_name_for_id(atlas_id) {
                if let Some(rx) = Self::spawn_single_atlas_load(ctx.clone(), atlas_id, name) {
                    self.atlas_reload_rx.borrow_mut().insert(atlas_id, rx);
                } else {
                    self.atlas_reload_failed.borrow_mut().insert(atlas_id);
                }
            }
        }
        false
    }

    /// Crop a raw (un-outlined) sprite region from `atlas_images` and pack it
    /// into the compact NEAREST `raw_atlas` on demand. Returns `(TextureId, uv)`.
    fn ensure_raw_sprite(
        &self,
        ctx: &egui::Context,
        atlas_id: u8,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
    ) -> Option<(egui::TextureId, Rect)> {
        let key = (atlas_id, x, y, w, h);
        {
            let cache = self.raw_atlas.borrow();
            if let Some(&slot) = cache.slots.get(&key) {
                return Some((cache.atlas.texture_id(slot), slot.uv));
            }
        }

        if !self.touch_or_request_atlas(ctx, atlas_id) {
            return None;
        }
        let atlas = self.get_atlas_image(atlas_id)?;

        let cropped = Self::crop_atlas_region(atlas_id, atlas, x, y, w, h)?;
        let color_image = ColorImage::from_rgba_unmultiplied(
            [cropped.width() as usize, cropped.height() as usize],
            cropped.as_raw(),
        );
        let mut cache = self.raw_atlas.borrow_mut();
        let slot = cache.atlas.insert(ctx, color_image);
        let tex_id = cache.atlas.texture_id(slot);
        cache.slots.insert(key, slot);
        Some((tex_id, slot.uv))
    }

    /// Returns cache statistics for profiling: (glow_count, dye_count, char_dye_count, estimated_bytes).
    /// Estimated bytes covers only the CPU-side image data retained in caches.
    #[cfg(feature = "profiling")]
    pub fn cache_stats(&self) -> (usize, usize, usize, usize) {
        let glow_count = self.glow_cache.len();
        let dye_count = self.dye_cache.len();
        let char_dye_count = self.char_dye_cache.len();
        let outlined_count = self.outlined_cache.len();

        let dye_bytes: usize = self
            .dye_cache
            .values()
            .map(|e| (e.width * e.height * 4) as usize)
            .sum();
        let char_dye_bytes: usize = self
            .char_dye_cache
            .values()
            .map(|img| (img.width() * img.height() * 4) as usize)
            .sum();
        let atlas_bytes: usize = self
            .atlas_images
            .values()
            .map(|img| (img.width() * img.height() * 4) as usize)
            .sum();

        // outlined_count reported via glow_count field (repurposed as total cached sprites)
        // We sum glow + outlined for the "baked" count
        (
            glow_count + outlined_count,
            dye_count,
            char_dye_count,
            dye_bytes + char_dye_bytes + atlas_bytes,
        )
    }

    /// Draw a sprite by sheet name and index -- for sprites not registered as
    /// objects (e.g. player discovery icons) but with known sheet coordinates.
    pub fn draw_sprite_by_sheet(
        &self,
        ui: &egui::Ui,
        sheet_name: &str,
        index: i32,
        rect: Rect,
    ) -> bool {
        self.draw_sprite_by_sheet_tinted(ui, sheet_name, index, rect, Color32::WHITE)
    }

    /// Like [`Self::draw_sprite_by_sheet`] but multiplies the sprite by `tint`,
    /// so a dark tint darkens only the sprite's own pixels (alpha-masked) rather
    /// than covering the tile with a rectangle.
    pub fn draw_sprite_by_sheet_tinted(
        &self,
        ui: &egui::Ui,
        sheet_name: &str,
        index: i32,
        rect: Rect,
        tint: Color32,
    ) -> bool {
        let sprite_data = match get_asset_manager().get_sprite(sheet_name, index) {
            Some(data) => data,
            None => return false,
        };

        if sprite_data.width < 4 || sprite_data.height < 4 {
            return false;
        }

        let (tex_id, uv) = match self.ensure_raw_sprite(
            ui.ctx(),
            sprite_data.atlas_id,
            sprite_data.x,
            sprite_data.y,
            sprite_data.width,
            sprite_data.height,
        ) {
            Some(pair) => pair,
            None => return false,
        };

        // Pixel-perfect scaling
        let dpi_scale = ui.ctx().pixels_per_point();
        let sprite_w = sprite_data.width as f32;
        let sprite_h = sprite_data.height as f32;
        let physical_rect_w = rect.width() * dpi_scale;
        let physical_rect_h = rect.height() * dpi_scale;
        let raw_scale = (physical_rect_w / sprite_w).min(physical_rect_h / sprite_h);
        let physical_scale = if raw_scale >= 1.0 {
            raw_scale.floor()
        } else {
            raw_scale
        };
        let scaled_w = (sprite_w * physical_scale) / dpi_scale;
        let scaled_h = (sprite_h * physical_scale) / dpi_scale;
        let draw_rect = Rect::from_center_size(rect.center(), egui::vec2(scaled_w, scaled_h));

        ui.painter().image(tex_id, draw_rect, uv, tint);
        true
    }

    /// Draw a forge/tooltip category icon (a frame of the `CollectionIcon`
    /// sheet) into `rect`. Frames are a fixed 16x16 grid, row-major.
    ///
    /// Returns false (drawing nothing) if the sheet isn't loaded, its geometry
    /// is unexpected, or the index is out of range, so callers can fall back to
    /// a text-only label.
    pub fn draw_collection_icon(&self, ui: &egui::Ui, index: i32, rect: Rect) -> bool {
        const FRAME: u32 = 16;

        let Some(texture) = self.collection_icon_texture.as_ref() else {
            return false;
        };
        let (sheet_w, sheet_h) = self.collection_icon_dims;
        if sheet_w < FRAME || sheet_h < FRAME || sheet_w % FRAME != 0 || sheet_h % FRAME != 0 {
            return false;
        }
        let cols = sheet_w / FRAME;
        let rows = sheet_h / FRAME;
        if index < 0 || (index as u32) >= cols * rows {
            return false;
        }
        let col = index as u32 % cols;
        let row = index as u32 / cols;

        let uv_min = Pos2::new(
            (col * FRAME) as f32 / sheet_w as f32,
            (row * FRAME) as f32 / sheet_h as f32,
        );
        let uv_max = Pos2::new(
            (col * FRAME + FRAME) as f32 / sheet_w as f32,
            (row * FRAME + FRAME) as f32 / sheet_h as f32,
        );
        let uv = Rect::from_min_max(uv_min, uv_max);

        // Pixel-perfect scaling (mirrors draw_sprite_by_sheet).
        let dpi_scale = ui.ctx().pixels_per_point();
        let physical_rect_w = rect.width() * dpi_scale;
        let physical_rect_h = rect.height() * dpi_scale;
        let raw_scale = (physical_rect_w / FRAME as f32).min(physical_rect_h / FRAME as f32);
        let physical_scale = if raw_scale >= 1.0 {
            raw_scale.floor()
        } else {
            raw_scale
        };
        let scaled = (FRAME as f32 * physical_scale) / dpi_scale;
        let draw_rect = Rect::from_center_size(rect.center(), egui::vec2(scaled, scaled));

        ui.painter()
            .image(texture.id(), draw_rect, uv, Color32::WHITE);
        true
    }

    /// Map an embedded legacy-portal sentinel id (from
    /// `get_dungeon_portal_map().get_portal_id`) to its embedded icon, or
    /// `None` for ordinary object ids.
    fn legacy_embed_icon(item_id: i32) -> Option<EmbeddedIcon> {
        realmhound_core::assets::legacy_embed_portal_index(item_id)
            .and_then(EmbeddedIcon::legacy_portal)
    }

    /// Compute an integer-scaled, centered rect for an embedded icon so it
    /// renders at the same physical size as an equivalent atlas sprite (which
    /// integer-scales its native pixels and centers them in the cell) instead
    /// of stretching to fill the whole rect.
    fn embedded_scaled_rect(&self, ui: &egui::Ui, icon: EmbeddedIcon, rect: Rect) -> Option<Rect> {
        let (_, slot) = self.ensure_embedded_icon(ui.ctx(), icon)?;
        let size = slot.size;
        let (sprite_w, sprite_h) = (size[0] as f32, size[1] as f32);
        if sprite_w < 1.0 || sprite_h < 1.0 {
            return None;
        }
        let dpi_scale = ui.ctx().pixels_per_point();
        let raw_scale =
            ((rect.width() * dpi_scale) / sprite_w).min((rect.height() * dpi_scale) / sprite_h);
        let physical_scale = if raw_scale >= 1.0 {
            raw_scale.floor()
        } else {
            raw_scale
        };
        let scaled_w = (sprite_w * physical_scale) / dpi_scale;
        let scaled_h = (sprite_h * physical_scale) / dpi_scale;
        Some(Rect::from_center_size(
            rect.center(),
            egui::vec2(scaled_w, scaled_h),
        ))
    }

    /// Compute a fractionally scaled, centered rect that fits an embedded icon
    /// inside `rect` while preserving its aspect ratio.
    fn embedded_filled_rect(&self, ui: &egui::Ui, icon: EmbeddedIcon, rect: Rect) -> Option<Rect> {
        let (_, slot) = self.ensure_embedded_icon(ui.ctx(), icon)?;
        let size = slot.size;
        let dpi_scale = ui.ctx().pixels_per_point();
        let sprite_w = size[0] as f32 / dpi_scale;
        let sprite_h = size[1] as f32 / dpi_scale;
        if sprite_w < 1.0 || sprite_h < 1.0 {
            return None;
        }
        let factor = (rect.width() / sprite_w).min(rect.height() / sprite_h);
        Some(Rect::from_center_size(
            rect.center(),
            egui::vec2(sprite_w * factor, sprite_h * factor),
        ))
    }

    /// Draw an embedded icon (from PNG assets compiled into the binary).
    pub fn draw_embedded_icon(&self, ui: &egui::Ui, icon: EmbeddedIcon, rect: Rect) -> bool {
        let Some((tex_id, slot)) = self.ensure_embedded_icon(ui.ctx(), icon) else {
            return false;
        };

        ui.painter().image(tex_id, rect, slot.uv, Color32::WHITE);
        true
    }

    /// Like [`Self::draw_embedded_icon`] but scales the icon up to fill `rect`
    /// while preserving its aspect ratio, centered. Unlike
    /// [`Self::draw_embedded_icon_fitted`] this uses fractional scaling, so a
    /// small PNG (e.g. the 13x12 Party icon) fills the same box as the integer-
    /// scaled atlas icons instead of rendering smaller.
    pub fn draw_embedded_icon_filled(&self, ui: &egui::Ui, icon: EmbeddedIcon, rect: Rect) -> bool {
        let Some(fitted) = self.embedded_filled_rect(ui, icon, rect) else {
            return false;
        };
        self.draw_embedded_icon(ui, icon, fitted)
    }

    /// Like [`Self::draw_embedded_icon`] but scales the icon to fit `rect` while
    /// preserving its aspect ratio, centered. Use for non-square icons (e.g. the
    /// tall Moonlight Village spirit flame) that would otherwise be stretched to
    /// the caller's rect shape.
    pub fn draw_embedded_icon_fitted(&self, ui: &egui::Ui, icon: EmbeddedIcon, rect: Rect) -> bool {
        let Some(fitted) = self.embedded_scaled_rect(ui, icon, rect) else {
            return false;
        };
        self.draw_embedded_icon(ui, icon, fitted)
    }

    /// Like [`Self::draw_embedded_icon`] but multiplies the icon by `tint`
    /// (alpha-masked), so callers can dim an embedded icon (e.g. a claimed
    /// mission's objective marker) without a covering rect.
    pub fn draw_embedded_icon_tinted(
        &self,
        ui: &egui::Ui,
        icon: EmbeddedIcon,
        rect: Rect,
        tint: Color32,
    ) -> bool {
        let Some((tex_id, slot)) = self.ensure_embedded_icon(ui.ctx(), icon) else {
            return false;
        };
        ui.painter().image(tex_id, rect, slot.uv, tint);
        true
    }

    /// Draw a tier-specific dungeon-modifier icon into `rect`. Returns false if
    /// the icon fails to decode.
    pub fn draw_modifier_icon(&self, ui: &egui::Ui, icon: ModTierIcon, rect: Rect) -> bool {
        let Some((tex_id, slot)) = self.ensure_modifier_icon(ui.ctx(), icon) else {
            return false;
        };
        ui.painter().image(tex_id, rect, slot.uv, Color32::WHITE);
        true
    }
    /// Apply tab-header display settings. Call on startup and whenever the
    /// appearance settings change so tab/sub-tab rendering stays in sync.
    pub fn set_tab_display(
        &mut self,
        mode: realmhound_core::settings::TabLabelMode,
        tooltips: bool,
    ) {
        self.tab_label_mode = mode;
        self.tab_tooltips = tooltips;
    }

    /// Render an icon+text button with selection state, for tab bars and similar
    /// UI elements. If `label_color` is `Some` it overrides the default text
    /// color. `tooltip` is the descriptive hover text for main tabs (`None` for
    /// sub-tabs). Icon/label visibility and the effective tooltip are derived
    /// from the configured [`TabLabelMode`] and tooltip toggle. Returns the
    /// button `Response` (check `.clicked()`).
    pub fn render_icon_button(
        &mut self,
        ui: &mut egui::Ui,
        icon: Option<TabIconSprite>,
        label: &str,
        is_selected: bool,
        label_color: Option<Color32>,
        tooltip: Option<&str>,
    ) -> egui::Response {
        use realmhound_core::settings::TabLabelMode;

        // Resolve the hover text before the mode remap hides the label.
        let effective_tooltip: Option<String> = if self.tab_tooltips {
            match self.tab_label_mode {
                // Icons-only hides the name, so surface it in the tooltip.
                TabLabelMode::IconsOnly => (!label.is_empty()).then(|| label.to_string()),
                // Otherwise keep the descriptive tooltip (main tabs only).
                _ => tooltip.filter(|t| !t.is_empty()).map(|t| t.to_string()),
            }
        } else {
            None
        };

        // Remap icon/label visibility per the configured display mode.
        let (icon, label): (Option<TabIconSprite>, &str) = match self.tab_label_mode {
            TabLabelMode::IconsAndText => (icon, label),
            TabLabelMode::IconsOnly => (icon, ""),
            TabLabelMode::TextOnly => (None, label),
        };

        // Calculate button size: icon + spacing + text
        let font_id = egui::TextStyle::Button.resolve(ui.style());
        let text_width = ui.fonts_mut(|f| {
            f.layout_no_wrap(label.to_string(), font_id.clone(), Color32::WHITE)
                .rect
                .width()
        });
        let has_icon = icon.is_some();
        let icon_space = if has_icon { TAB_ICON_SIZE + 4.0 } else { 0.0 };
        let button_height = (TAB_ICON_SIZE + 8.0).max(ui.spacing().interact_size.y); // fit icon with padding
                                                                                     // Icons-only tabs render as a square button with the icon centered
                                                                                     // (no trailing label space), so both margins stay equal.
        let icon_only = has_icon && label.is_empty();
        let button_width = if icon_only {
            button_height
        } else {
            icon_space + text_width + 12.0 // icon + spacing + text + padding
        };

        let (rect, response) = ui.allocate_exact_size(
            egui::vec2(button_width, button_height),
            egui::Sense::click(),
        );

        // Draw selection background
        let visuals = ui.style().interact_selectable(&response, is_selected);
        let bg_fill = if is_selected {
            // Selected tab uses a lighter shade of the normal tab color rather
            // than the theme accent.
            lighten_color(ui.visuals().widgets.inactive.bg_fill, 28)
        } else {
            visuals.bg_fill
        };
        ui.painter().rect(
            rect,
            visuals.corner_radius,
            bg_fill,
            visuals.bg_stroke,
            egui::StrokeKind::Outside,
        );

        let mut text_x = rect.min.x + 4.0;

        // Draw icon on the left (if available), or centered when icon-only.
        if let Some(icon_sprite) = icon {
            let icon_x = if icon_only {
                rect.center().x - TAB_ICON_SIZE / 2.0
            } else {
                rect.min.x + 4.0
            };
            let icon_rect = egui::Rect::from_min_size(
                egui::pos2(icon_x, rect.center().y - TAB_ICON_SIZE / 2.0),
                egui::vec2(TAB_ICON_SIZE, TAB_ICON_SIZE),
            );

            let icon_drawn = match icon_sprite {
                TabIconSprite::ObjectId(id) => self.draw_outlined_sprite_in_rect(ui, id, icon_rect),
                TabIconSprite::ObjectIdFilled(id) => {
                    self.draw_outlined_sprite_in_rect_filled(ui, id, icon_rect)
                }
                TabIconSprite::SheetIndex(sheet, index) => {
                    self.draw_outlined_sprite_by_sheet(ui, sheet, index, icon_rect)
                }
                TabIconSprite::Embedded(embedded) => {
                    self.draw_outlined_embedded_icon(ui, embedded, icon_rect)
                }
                TabIconSprite::EmbeddedFilled(embedded) => {
                    self.draw_outlined_embedded_icon_filled(ui, embedded, icon_rect)
                }
                TabIconSprite::Character {
                    sprite_id,
                    tex1,
                    tex2,
                } => self
                    .draw_dyed_outlined_character_sprite(ui, sprite_id, icon_rect, 6, tex1, tex2),
                TabIconSprite::Text(glyph) => {
                    ui.painter().text(
                        icon_rect.center(),
                        egui::Align2::CENTER_CENTER,
                        glyph,
                        egui::FontId::proportional(TAB_ICON_SIZE * 0.78),
                        Color32::WHITE,
                    );
                    true
                }
            };

            // Fallback: draw a placeholder if icon failed
            if !icon_drawn {
                ui.painter()
                    .rect_filled(icon_rect, 2.0, Color32::from_gray(60));
            }

            text_x = icon_rect.max.x + 4.0;
        }

        // Draw label using painter (doesn't interfere with click handling)
        let text_pos = egui::pos2(
            text_x,
            rect.center().y - ui.text_style_height(&egui::TextStyle::Button) / 2.0,
        );
        let text_color = if is_selected {
            Color32::WHITE
        } else {
            label_color.unwrap_or_else(|| visuals.text_color())
        };
        ui.painter()
            .text(text_pos, egui::Align2::LEFT_TOP, label, font_id, text_color);

        if let Some(tip) = effective_tooltip {
            response.hover_tip(tip)
        } else {
            response
        }
    }

    /// Render an icon sprite in a rect (no button chrome), e.g. inline with text
    /// in collapsible section headers. Returns true if the icon was rendered.
    pub fn render_icon(&mut self, ui: &egui::Ui, icon: Option<TabIconSprite>, rect: Rect) -> bool {
        let Some(icon_sprite) = icon else {
            return false;
        };

        let icon_drawn = match icon_sprite {
            TabIconSprite::ObjectId(id) => self.draw_sprite_in_rect(ui, id, rect),
            TabIconSprite::ObjectIdFilled(id) => {
                self.draw_outlined_sprite_in_rect_filled(ui, id, rect)
            }
            TabIconSprite::SheetIndex(sheet, index) => {
                self.draw_sprite_by_sheet(ui, sheet, index, rect)
            }
            TabIconSprite::Embedded(embedded) => self.draw_embedded_icon(ui, embedded, rect),
            TabIconSprite::EmbeddedFilled(embedded) => {
                self.draw_embedded_icon_filled(ui, embedded, rect)
            }
            TabIconSprite::Character {
                sprite_id,
                tex1,
                tex2,
            } => self.draw_dyed_outlined_character_sprite(ui, sprite_id, rect, 6, tex1, tex2),
            TabIconSprite::Text(glyph) => {
                ui.painter().text(
                    rect.center(),
                    egui::Align2::CENTER_CENTER,
                    glyph,
                    egui::FontId::proportional(TAB_ICON_SIZE * 0.78),
                    Color32::WHITE,
                );
                true
            }
        };

        // Fallback: draw a placeholder if icon failed
        if !icon_drawn {
            ui.painter().rect_filled(rect, 2.0, Color32::from_gray(60));
        }

        icon_drawn
    }

    /// Draw a sprite with custom rect (for integration with existing code).
    /// Uses the standard sprite lookup (not direction-aware).
    /// Automatically generates dye-composited textures for dye/cloth items.
    pub fn draw_sprite_in_rect(&mut self, ui: &egui::Ui, item_id: i32, rect: Rect) -> bool {
        self.draw_sprite_in_rect_tinted(ui, item_id, rect, Color32::WHITE)
    }

    /// Same as [`Self::draw_sprite_in_rect`] but multiplies the sprite image by
    /// `tint` (e.g. a semi-transparent white to fade the icon).
    pub fn draw_sprite_in_rect_tinted(
        &mut self,
        ui: &egui::Ui,
        item_id: i32,
        rect: Rect,
        tint: Color32,
    ) -> bool {
        // Cull off-screen sprites: skip the asset lookup + paint entirely when the
        // rect is outside the current clip (e.g. rows scrolled out of a list).
        if !ui.is_rect_visible(rect) {
            return true;
        }
        // Embedded legacy portals ship as PNGs rather than atlas sprites. Match
        // the atlas path's integer-scale-and-center sizing so they render the
        // same size as real portal sprites (not stretched to fill the rect).
        if let Some(icon) = Self::legacy_embed_icon(item_id) {
            let draw_rect = self.embedded_scaled_rect(ui, icon, rect).unwrap_or(rect);
            return self.draw_embedded_icon_tinted(ui, icon, draw_rect, tint);
        }
        // Ensure dye image is ready (no-op for non-dye items)
        self.ensure_dye_cache(ui.ctx(), item_id);
        // Use dye-composited texture if available (packed lazily into raw_atlas)
        if let Some(entry) = self.dye_cache.get_mut(&item_id) {
            let (tex_id, uv) = {
                let mut cache = self.raw_atlas.borrow_mut();
                let slot = *entry.slot.get_or_insert_with(|| {
                    let color_image = ColorImage::from_rgba_unmultiplied(
                        [entry.width as usize, entry.height as usize],
                        entry.image.as_raw(),
                    );
                    cache.atlas.insert(ui.ctx(), color_image)
                });
                (cache.atlas.texture_id(slot), slot.uv)
            };
            let dpi_scale = ui.ctx().pixels_per_point();
            let sprite_w = entry.width as f32;
            let sprite_h = entry.height as f32;
            let physical_rect_w = rect.width() * dpi_scale;
            let physical_rect_h = rect.height() * dpi_scale;
            let raw_scale = (physical_rect_w / sprite_w).min(physical_rect_h / sprite_h);
            let physical_scale = if raw_scale >= 1.0 {
                raw_scale.floor()
            } else {
                raw_scale
            };
            let scaled_w = (sprite_w * physical_scale) / dpi_scale;
            let scaled_h = (sprite_h * physical_scale) / dpi_scale;
            let draw_rect = Rect::from_center_size(rect.center(), egui::vec2(scaled_w, scaled_h));
            ui.painter().image(tex_id, draw_rect, uv, tint);
            return true;
        }

        // Use the standard sprite lookup (not direction-aware)
        // This works for items, bags, and mobs that don't have animated sprites
        let sprite_data = match get_asset_manager().get_object_sprite(item_id) {
            Some(data) => data,
            None => {
                return false;
            }
        };

        // Skip sprites that are too small (likely placeholders or errors)
        if sprite_data.width < 4 || sprite_data.height < 4 {
            return false;
        }

        // Fast path: if already trimmed & cached in `raw_atlas`, draw without
        // requiring CPU `atlas_images` to be resident (zero flicker after eviction).
        let cached_trim = self
            .trim_cache
            .get(&(
                sprite_data.atlas_id,
                sprite_data.x,
                sprite_data.y,
                sprite_data.width,
                sprite_data.height,
            ))
            .copied();

        let (sprite_x, sprite_y, sprite_pw, sprite_ph) = if let Some(t) = cached_trim {
            t
        } else {
            if !self.touch_or_request_atlas(ui.ctx(), sprite_data.atlas_id) {
                return false;
            }
            let Some(t) = self.trimmed_region(
                sprite_data.atlas_id,
                sprite_data.x,
                sprite_data.y,
                sprite_data.width,
                sprite_data.height,
            ) else {
                return false;
            };
            t
        };

        let (tex_id, uv) = match self.ensure_raw_sprite(
            ui.ctx(),
            sprite_data.atlas_id,
            sprite_x,
            sprite_y,
            sprite_pw,
            sprite_ph,
        ) {
            Some(pair) => pair,
            None => return false,
        };

        // Pixel-perfect scaling accounting for DPI
        // We need physical pixels to be an integer multiple of sprite size
        let dpi_scale = ui.ctx().pixels_per_point();
        let sprite_w = sprite_pw as f32;
        let sprite_h = sprite_ph as f32;

        // Calculate the maximum physical pixel scale that fits in the rect
        let physical_rect_w = rect.width() * dpi_scale;
        let physical_rect_h = rect.height() * dpi_scale;
        let raw_scale = (physical_rect_w / sprite_w).min(physical_rect_h / sprite_h);
        // Use integer scaling when sprite fits (crisp pixels), fractional when it doesn't
        let physical_scale = if raw_scale >= 1.0 {
            raw_scale.floor()
        } else {
            raw_scale
        };

        // Convert back to logical pixels
        let scaled_w = (sprite_w * physical_scale) / dpi_scale;
        let scaled_h = (sprite_h * physical_scale) / dpi_scale;

        // Center the scaled sprite in the rect
        let center = rect.center();
        let draw_rect = Rect::from_center_size(center, egui::vec2(scaled_w, scaled_h));

        ui.painter().image(tex_id, draw_rect, uv, tint);

        true
    }

    /// If `item_id` is a forge Blueprint, stamp the unlocked item's icon in the
    /// top-left corner of `slot_rect` with a 1px black outline in the shape of
    /// the item (matching the Quests reward look). No-op for non-blueprints, so
    /// this is safe to call for any item icon.
    pub fn draw_blueprint_unlock_overlay(&mut self, ui: &egui::Ui, item_id: i32, slot_rect: Rect) {
        let unlocked_id = match get_asset_manager().blueprint_unlocked_item(item_id) {
            Some((id, _)) => id,
            None => return,
        };
        let o = (slot_rect.width() * 0.55).max(12.0).min(slot_rect.width());
        let overlay = Rect::from_min_size(slot_rect.left_top(), egui::vec2(o, o));
        // Black silhouette outline: draw the sprite tinted solid black offset in
        // 8 directions, then the real sprite on top.
        for (dx, dy) in [
            (-1.0, 0.0),
            (1.0, 0.0),
            (0.0, -1.0),
            (0.0, 1.0),
            (-1.0, -1.0),
            (1.0, -1.0),
            (-1.0, 1.0),
            (1.0, 1.0),
        ] {
            let r = overlay.translate(egui::vec2(dx, dy));
            self.draw_sprite_in_rect_tinted(ui, unlocked_id, r, Color32::BLACK);
        }
        self.draw_sprite_in_rect(ui, unlocked_id, overlay);
    }

    ///
    /// `tier_idx`: 0 = Uncommon (1 enchant), 1 = Rare (2), 2 = Legendary (3),
    /// 3 = Divine (4+). Returns false if the overlay textures haven't been
    /// loaded yet (call `load_overlay_sprites` once at startup).
    pub fn draw_enchant_tier_in_rect(&self, ui: &egui::Ui, tier_idx: usize, rect: Rect) -> bool {
        self.draw_enchant_tier_in_rect_tinted(ui, tier_idx, rect, Color32::WHITE)
    }

    /// Same as [`Self::draw_enchant_tier_in_rect`], but multiplies the gem image
    /// by `tint` (e.g. a dark grey to darken it alongside a darkened sprite for
    /// not-yet-unlocked rarities).
    pub fn draw_enchant_tier_in_rect_tinted(
        &self,
        ui: &egui::Ui,
        tier_idx: usize,
        rect: Rect,
        tint: Color32,
    ) -> bool {
        let Some((tex_id, slot)) = self.ensure_enchant_slot(ui.ctx(), tier_idx) else {
            return false;
        };
        // Enchant sprites are 16x16; use pixel-perfect integer scaling.
        let dpi_scale = ui.ctx().pixels_per_point();
        let sprite_native = 16.0_f32;
        let physical_rect = rect.width().min(rect.height()) * dpi_scale;
        let physical_scale = (physical_rect / sprite_native).floor().max(1.0);
        let size = (sprite_native * physical_scale) / dpi_scale;
        let draw_rect = Rect::from_center_size(rect.center(), egui::vec2(size, size));
        ui.painter().image(tex_id, draw_rect, slot.uv, tint);
        true
    }

    /// Draw the enchant-tier gem scaled to fill `rect` exactly (fractional, not
    /// integer-snapped). Unlike [`Self::draw_enchant_tier_in_rect`], this honors
    /// rects smaller than the 16px native gem, so it can be used for small corner
    /// badges over item icons.
    pub fn draw_enchant_tier_in_rect_scaled(
        &self,
        ui: &egui::Ui,
        tier_idx: usize,
        rect: Rect,
    ) -> bool {
        let Some((tex_id, slot)) = self.ensure_enchant_smooth_slot(ui.ctx(), tier_idx) else {
            return false;
        };
        ui.painter().image(tex_id, rect, slot.uv, Color32::WHITE);
        true
    }
    /// Uses the same technique as enchanted items: draws 8 offset black copies then
    /// the real sprite on top.  If the item has a dye-composited texture, that is
    /// drawn instead of the raw atlas sprite.
    pub fn draw_outlined_sprite_in_rect(
        &mut self,
        ui: &egui::Ui,
        item_id: i32,
        rect: Rect,
    ) -> bool {
        if !ui.is_rect_visible(rect) {
            return true;
        }

        if let Some(icon) = Self::legacy_embed_icon(item_id) {
            return self.draw_outlined_embedded_icon(ui, icon, rect);
        }

        self.ensure_dye_cache(ui.ctx(), item_id);

        // Compute integer scale for this sprite in this rect
        let scale = self.compute_sprite_scale(item_id, ui, rect);
        if scale == 0 {
            return false;
        }

        if self.ensure_outlined_cache(ui.ctx(), item_id, scale) {
            let offset = self.content_offset_display(item_id, ui, scale);
            let slot = self.outlined_cache[&(item_id, scale)];
            let draw_rect = Self::centered_rect_for_size(ui, slot.size, rect, offset);
            ui.painter().image(
                self.outlined_atlas.texture_id(slot),
                draw_rect,
                slot.uv,
                Color32::WHITE,
            );
            count_draw_call();
            count_outlined_sprite();
            return true;
        }

        false
    }

    /// Draws the shiny sparkle overlay in the top-left corner of `rect`,
    /// sized to 1/4 of the rect (matching the "All Items" item-slot rendering).
    /// Pass the full slot rect (not the inset art rect) so the sparkle has the
    /// same top/left margin as the loot tiles and isn't clipped. `tint` allows
    /// darkening the sparkle for unobtained collection items.
    pub fn draw_shiny_overlay_in_rect(&self, ui: &egui::Ui, rect: Rect, tint: Color32) {
        if !ui.is_rect_visible(rect) {
            return;
        }
        let Some((tex_id, slot)) = self.ensure_shiny_slot(ui.ctx()) else {
            return;
        };
        let dpi_scale = ui.ctx().pixels_per_point();
        let target_physical = (rect.width() / 4.0 * dpi_scale).round();
        let overlay_size = target_physical / dpi_scale;
        let shiny_rect =
            Rect::from_min_size(rect.left_top(), Vec2::new(overlay_size, overlay_size));
        ui.painter().image(tex_id, shiny_rect, slot.uv, tint);
    }

    /// Like [`Self::draw_outlined_sprite_in_rect`] but scales by the sprite's
    /// native frame size rather than its trimmed bounds, so padded item art
    /// renders at a consistent proportion (matching the enchant-glow path)
    /// instead of overflowing the cell. Used for gear item icons.
    pub fn draw_outlined_sprite_in_rect_native(
        &mut self,
        ui: &egui::Ui,
        item_id: i32,
        rect: Rect,
    ) -> bool {
        if !ui.is_rect_visible(rect) {
            return true;
        }

        self.ensure_dye_cache(ui.ctx(), item_id);

        let scale = self.compute_sprite_scale_ex(item_id, ui, rect, false);
        if scale == 0 {
            return false;
        }

        if self.ensure_outlined_cache(ui.ctx(), item_id, scale) {
            let offset = self.content_offset_display(item_id, ui, scale);
            let slot = self.outlined_cache[&(item_id, scale)];
            let draw_rect = Self::centered_rect_for_size(ui, slot.size, rect, offset);
            ui.painter().image(
                self.outlined_atlas.texture_id(slot),
                draw_rect,
                slot.uv,
                Color32::WHITE,
            );
            count_draw_call();
            count_outlined_sprite();
            return true;
        }

        false
    }

    /// Like [`Self::draw_outlined_sprite_in_rect_native`] but applies `tint`
    /// (used to render unobtained collection items darkened, while keeping the
    /// same native-frame scaling/padding as obtained items and loot tiles).
    pub fn draw_outlined_sprite_in_rect_native_tinted(
        &mut self,
        ui: &egui::Ui,
        item_id: i32,
        rect: Rect,
        tint: Color32,
    ) -> bool {
        if !ui.is_rect_visible(rect) {
            return true;
        }

        self.ensure_dye_cache(ui.ctx(), item_id);

        let scale = self.compute_sprite_scale_ex(item_id, ui, rect, false);
        if scale == 0 {
            return false;
        }

        if self.ensure_outlined_cache(ui.ctx(), item_id, scale) {
            let offset = self.content_offset_display(item_id, ui, scale);
            let slot = self.outlined_cache[&(item_id, scale)];
            let draw_rect = Self::centered_rect_for_size(ui, slot.size, rect, offset);
            ui.painter().image(
                self.outlined_atlas.texture_id(slot),
                draw_rect,
                slot.uv,
                tint,
            );
            count_draw_call();
            count_outlined_sprite();
            return true;
        }

        false
    }

    /// Draw a sprite's baked contour-outlined texture scaled to *fill* `rect`
    /// (aspect-preserving, fractional). Unlike [`Self::draw_outlined_sprite_in_rect`]
    /// which uses crisp integer scaling and can leave physically-large sprites
    /// (e.g. 16x16 "big" portal art) small inside a tab-icon box, this upscales
    /// to match the visual size of sprites whose native art already fills the box.
    pub fn draw_outlined_sprite_in_rect_filled(
        &mut self,
        ui: &egui::Ui,
        item_id: i32,
        rect: Rect,
    ) -> bool {
        if !ui.is_rect_visible(rect) {
            return true;
        }

        if let Some(icon) = Self::legacy_embed_icon(item_id) {
            return self.draw_outlined_embedded_icon(ui, icon, rect);
        }

        self.ensure_dye_cache(ui.ctx(), item_id);

        let scale = self.compute_sprite_scale(item_id, ui, rect);
        if scale == 0 {
            return false;
        }

        if self.ensure_outlined_cache(ui.ctx(), item_id, scale) {
            let slot = self.outlined_cache[&(item_id, scale)];
            let dpi_scale = ui.ctx().pixels_per_point();
            let tex_w = slot.size[0] as f32 / dpi_scale;
            let tex_h = slot.size[1] as f32 / dpi_scale;
            if tex_w <= 0.0 || tex_h <= 0.0 {
                return false;
            }
            let factor = (rect.width() / tex_w).min(rect.height() / tex_h);
            let draw_rect =
                Rect::from_center_size(rect.center(), egui::vec2(tex_w * factor, tex_h * factor));
            ui.painter().image(
                self.outlined_atlas.texture_id(slot),
                draw_rect,
                slot.uv,
                Color32::WHITE,
            );
            count_draw_call();
            count_outlined_sprite();
            return true;
        }

        false
    }

    /// Draw an object sprite with a 1px black outline, extending the source
    /// region below the authored `position` rect so contiguous art the rect
    /// crops off is included (e.g. exaltation banners recorded as 24x16 while
    /// the full banner with pole/tassels spans ~24x31 in the atlas). The full
    /// opaque region within a `cell_h`-tall box anchored at the sprite origin is
    /// trimmed to its opaque bounds, baked with an outline, and fit into `rect`.
    pub fn draw_object_full_outlined_in_rect(
        &mut self,
        ui: &egui::Ui,
        item_id: i32,
        rect: Rect,
        cell_h: i32,
    ) -> bool {
        if !ui.is_rect_visible(rect) {
            return true;
        }

        let sprite = match get_asset_manager().get_object_sprite(item_id) {
            Some(s) => s,
            None => return false,
        };
        let (aw, ah) = match self.atlas_dimensions.get(&sprite.atlas_id) {
            Some(&d) => (d.0 as i32, d.1 as i32),
            None => return false,
        };

        // Extend the source box downward to `cell_h`, then trim to opaque bounds
        // so the pole/tassels below the authored rect are captured.
        if sprite.x < 0 || sprite.y < 0 || sprite.x >= aw || sprite.y >= ah {
            return false;
        }
        let box_w = sprite.width.max(1).min(aw - sprite.x);
        let box_h = cell_h.max(sprite.height).min(ah - sprite.y);
        let Some((tx, ty, tw, th)) = self.trimmed_region_or_request(
            ui.ctx(),
            sprite.atlas_id,
            sprite.x,
            sprite.y,
            box_w,
            box_h,
        ) else {
            return false;
        };
        if tw < 4 || th < 4 {
            return false;
        }

        // Integer scale that fits the trimmed region into `rect`.
        let dpi = ui.ctx().pixels_per_point();
        let raw = ((rect.width() * dpi) / tw as f32).min((rect.height() * dpi) / th as f32);
        let scale = if raw >= 1.0 { raw.floor() as u32 } else { 1 }.max(1);

        if self.ensure_outlined_full_cache(
            ui.ctx(),
            item_id,
            scale,
            sprite.atlas_id,
            tx,
            ty,
            tw,
            th,
        ) {
            let slot = self.outlined_full_cache[&(item_id, scale)];
            let draw_rect = Self::centered_rect_for_size(ui, slot.size, rect, egui::Vec2::ZERO);
            ui.painter().image(
                self.outlined_atlas.texture_id(slot),
                draw_rect,
                slot.uv,
                Color32::WHITE,
            );
            count_draw_call();
            count_outlined_sprite();
            return true;
        }

        false
    }

    #[allow(clippy::too_many_arguments)]
    fn ensure_outlined_full_cache(
        &mut self,
        ctx: &egui::Context,
        item_id: i32,
        scale: u32,
        atlas_id: u8,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
    ) -> bool {
        let key = (item_id, scale);
        if self.outlined_full_cache.contains_key(&key) {
            return true;
        }
        if !self.touch_or_request_atlas(ctx, atlas_id) {
            return false;
        }
        let atlas = match self.get_atlas_image(atlas_id) {
            Some(a) => a,
            None => return false,
        };
        let src = match Self::crop_atlas_region(atlas_id, atlas, x, y, w, h) {
            Some(image) => image,
            None => return false,
        };
        let scaled = image::imageops::resize(
            &src,
            w as u32 * scale,
            h as u32 * scale,
            image::imageops::FilterType::Nearest,
        );
        if scaled.width() == 0 || scaled.height() == 0 {
            return false;
        }
        let baked = Self::bake_outline(&scaled);
        let color_image = ColorImage::from_rgba_unmultiplied(
            [baked.width() as usize, baked.height() as usize],
            baked.as_raw(),
        );
        let slot = self.outlined_atlas.insert(ctx, color_image);
        self.outlined_full_cache.insert(key, slot);
        true
    }

    /// Compute the integer scale for a sprite displayed in `rect`.
    /// Returns 0 if the sprite can't be resolved.
    fn compute_sprite_scale(&mut self, item_id: i32, ui: &egui::Ui, rect: Rect) -> u32 {
        self.compute_sprite_scale_ex(item_id, ui, rect, true)
    }

    /// Integer scale for a sprite in `rect`. When `fill_trimmed` is true the
    /// scale is derived from the sprite's trimmed (opaque) bounds so padded art
    /// fills the cell (used by header/portal icons). When false it uses the
    /// native frame size, matching the enchant-glow path so items render at a
    /// consistent proportion instead of overflowing their cell.
    fn compute_sprite_scale_ex(
        &mut self,
        item_id: i32,
        ui: &egui::Ui,
        rect: Rect,
        fill_trimmed: bool,
    ) -> u32 {
        // Always scale relative to the NATIVE base sprite size (not the dye
        // composite, which may be pre-upscaled). This keeps dye/cloth items on
        // the same integer-scaling path as normal sprites so their baked outline
        // stays a crisp 1px. Padded sheets scale by their trimmed (opaque) size
        // so the visible art fills the cell instead of rendering small.
        let sprite_data = match get_asset_manager().get_object_sprite(item_id) {
            Some(data) => data,
            None => return 0,
        };
        if sprite_data.width < 4 || sprite_data.height < 4 {
            return 0;
        }
        let (sprite_w, sprite_h) = if fill_trimmed {
            let Some((_, _, tw, th)) = self.trimmed_region_or_request(
                ui.ctx(),
                sprite_data.atlas_id,
                sprite_data.x,
                sprite_data.y,
                sprite_data.width,
                sprite_data.height,
            ) else {
                return 0;
            };
            if dense_trim_for_scale(item_id) {
                let Some((dw, dh)) = self.dense_trim_wh(
                    Some(ui.ctx()),
                    sprite_data.atlas_id,
                    sprite_data.x,
                    sprite_data.y,
                    sprite_data.width,
                    sprite_data.height,
                    1,
                ) else {
                    return 0;
                };
                (dw.max(1) as f32, dh.max(1) as f32)
            } else {
                (tw as f32, th as f32)
            }
        } else {
            (sprite_data.width as f32, sprite_data.height as f32)
        };
        let dpi_scale = ui.ctx().pixels_per_point();
        let physical_rect_w = rect.width() * dpi_scale;
        let physical_rect_h = rect.height() * dpi_scale;
        let raw_scale = (physical_rect_w / sprite_w).min(physical_rect_h / sprite_h);
        let scale = if raw_scale >= 1.0 {
            raw_scale.floor() as u32
        } else {
            1
        };
        scale.max(1)
    }

    /// Center a baked sprite of pixel dimensions `size` in `rect` at 1:1
    /// physical pixel mapping. `offset` shifts the draw position (display
    /// points) so item content centers in the cell.
    fn centered_rect_for_size(
        ui: &egui::Ui,
        size: [usize; 2],
        rect: Rect,
        offset: egui::Vec2,
    ) -> Rect {
        let dpi_scale = ui.ctx().pixels_per_point();
        let tex_w = size[0] as f32 / dpi_scale;
        let tex_h = size[1] as f32 / dpi_scale;
        let draw = Rect::from_center_size(rect.center() + offset, egui::vec2(tex_w, tex_h));
        // Snap the top-left to the physical pixel grid. The texture is baked at
        // an integer scale (1 texel = 1 physical pixel), so an unaligned origin
        // makes NEAREST sampling drop/duplicate edge rows, producing an uneven
        // outline. Aligning to whole physical pixels keeps the border a crisp 1px.
        let snapped_min = Pos2::new(
            (draw.min.x * dpi_scale).round() / dpi_scale,
            (draw.min.y * dpi_scale).round() / dpi_scale,
        );
        Rect::from_min_size(snapped_min, draw.size())
    }

    fn checked_region(
        x: i32,
        y: i32,
        width: i32,
        height: i32,
        atlas_width: u32,
        atlas_height: u32,
    ) -> Option<(u32, u32, u32, u32)> {
        let x = u32::try_from(x).ok()?;
        let y = u32::try_from(y).ok()?;
        let width = u32::try_from(width).ok().filter(|&value| value > 0)?;
        let height = u32::try_from(height).ok().filter(|&value| value > 0)?;
        if x.checked_add(width)? > atlas_width || y.checked_add(height)? > atlas_height {
            return None;
        }
        Some((x, y, width, height))
    }

    fn crop_atlas_region(
        atlas_id: u8,
        atlas: &DynamicImage,
        x: i32,
        y: i32,
        width: i32,
        height: i32,
    ) -> Option<RgbaImage> {
        let Some((x, y, width, height)) =
            Self::checked_region(x, y, width, height, atlas.width(), atlas.height())
        else {
            tracing::debug!(
                atlas_id,
                x,
                y,
                width,
                height,
                atlas_width = atlas.width(),
                atlas_height = atlas.height(),
                "[ASSETS] Skipping invalid sprite atlas region"
            );
            return None;
        };
        Some(atlas.crop_imm(x, y, width, height).to_rgba8())
    }

    /// Opaque bounding box `(x, y, w, h)` of a valid sprite region within the
    /// atlas, trimmed to its non-transparent pixels. Triggers an async reload
    /// if the required CPU atlas was idle-evicted.
    fn trimmed_region_or_request(
        &mut self,
        ctx: &egui::Context,
        atlas_id: u8,
        x: i32,
        y: i32,
        width: i32,
        height: i32,
    ) -> Option<(i32, i32, i32, i32)> {
        let key = (atlas_id, x, y, width, height);
        if let Some(&r) = self.trim_cache.get(&key) {
            return Some(r);
        }
        if !self.touch_or_request_atlas(ctx, atlas_id) {
            return None;
        }
        self.trimmed_region(atlas_id, x, y, width, height)
    }

    /// Opaque bounding box `(x, y, w, h)` of a valid sprite region within the
    /// atlas, trimmed to its non-transparent pixels.
    fn trimmed_region(
        &mut self,
        atlas_id: u8,
        x: i32,
        y: i32,
        width: i32,
        height: i32,
    ) -> Option<(i32, i32, i32, i32)> {
        let key = (atlas_id, x, y, width, height);
        if let Some(&r) = self.trim_cache.get(&key) {
            return Some(r);
        }
        let full = (x, y, width, height);
        let atlas = match self.get_atlas_image(atlas_id) {
            Some(a) => {
                self.atlas_last_used
                    .borrow_mut()
                    .insert(atlas_id, Instant::now());
                a
            }
            None => return None,
        };
        let Some((_, _, checked_width, checked_height)) =
            Self::checked_region(x, y, width, height, atlas.width(), atlas.height())
        else {
            tracing::debug!(
                atlas_id,
                x,
                y,
                width,
                height,
                atlas_width = atlas.width(),
                atlas_height = atlas.height(),
                "[ASSETS] Skipping invalid sprite atlas region"
            );
            return None;
        };
        let (w, h) = (checked_width as i32, checked_height as i32);
        let (mut min_x, mut min_y, mut max_x, mut max_y) = (w, h, -1i32, -1i32);
        for dy in 0..h {
            for dx in 0..w {
                let px = atlas.get_pixel((x + dx) as u32, (y + dy) as u32);
                if px[3] > 0 {
                    min_x = min_x.min(dx);
                    min_y = min_y.min(dy);
                    max_x = max_x.max(dx);
                    max_y = max_y.max(dy);
                }
            }
        }
        let trimmed = if max_x < 0 {
            full
        } else {
            (x + min_x, y + min_y, max_x - min_x + 1, max_y - min_y + 1)
        };
        self.trim_cache.insert(key, trimmed);
        Some(trimmed)
    }

    /// Opaque bounding box `(width, height)` ignoring thin protrusions (cached
    /// so scale stays stable after CPU atlas idle eviction).
    fn dense_trim_wh(
        &mut self,
        ctx: Option<&egui::Context>,
        atlas_id: u8,
        x: i32,
        y: i32,
        width: i32,
        height: i32,
        min_count: u32,
    ) -> Option<(i32, i32)> {
        let key = (atlas_id, x, y, width, height, min_count);
        if let Some(&wh) = self.dense_trim_cache.get(&key) {
            return Some(wh);
        }
        if let Some(ctx) = ctx {
            if !self.touch_or_request_atlas(ctx, atlas_id) {
                return None;
            }
        }
        let atlas = self.get_atlas_image(atlas_id)?;
        if Self::checked_region(x, y, width, height, atlas.width(), atlas.height()).is_none() {
            return Some((width, height));
        }
        let (w, h) = (width as usize, height as usize);
        let mut cols = vec![0u32; w];
        let mut rows = vec![0u32; h];
        for dy in 0..height {
            for dx in 0..width {
                if atlas.get_pixel((x + dx) as u32, (y + dy) as u32)[3] > 0 {
                    cols[dx as usize] += 1;
                    rows[dy as usize] += 1;
                }
            }
        }
        let span = |v: &[u32]| -> Option<(usize, usize)> {
            let first = v.iter().position(|&c| c > min_count)?;
            let last = v.iter().rposition(|&c| c > min_count)?;
            Some((first, last))
        };
        let wh = match (span(&cols), span(&rows)) {
            (Some((cl, cr)), Some((rt, rb))) => ((cr - cl + 1) as i32, (rb - rt + 1) as i32),
            _ => (width, height),
        };
        self.dense_trim_cache.insert(key, wh);
        Some(wh)
    }

    /// True when the sprite's native (trimmed) art is larger than `rect` in
    /// either dimension, so the integer-scaling native draw path -- which never
    /// scales below 1x -- would overflow the cell. Callers can route such
    /// sprites to the fractional fit path instead. Large boss sheets (e.g. the
    /// 32x32 encounter bosses) trip this in the 16px objective/pill tiles.
    pub fn sprite_exceeds_cell(&mut self, item_id: i32, ui: &egui::Ui, rect: Rect) -> bool {
        let sd = match get_asset_manager().get_object_sprite(item_id) {
            Some(s) => s,
            None => return false,
        };
        let Some((_, _, tw, th)) =
            self.trimmed_region_or_request(ui.ctx(), sd.atlas_id, sd.x, sd.y, sd.width, sd.height)
        else {
            return false;
        };
        let dpi = ui.ctx().pixels_per_point();
        (tw as f32) > rect.width() * dpi || (th as f32) > rect.height() * dpi
    }

    /// Draw a sprite into a fixed cell the way a boss portrait wants it: crisp
    /// integer scaling while the art fits the cell, and the fractional,
    /// aspect-preserving fit once the art is physically larger. Boss sheets vary
    /// widely -- The Shattered Queen's statue art fills a 32x32 frame, most
    /// bosses' trimmed art is about 20px -- so without this an oversized portrait
    /// is drawn at 1x and spills over its row instead of matching the text height.
    pub fn draw_outlined_sprite_fitting_cell(
        &mut self,
        ui: &egui::Ui,
        item_id: i32,
        rect: Rect,
    ) -> bool {
        if self.sprite_exceeds_cell(item_id, ui, rect) {
            return self.draw_outlined_sprite_in_rect_filled(ui, item_id, rect);
        }
        self.draw_outlined_sprite_in_rect(ui, item_id, rect)
    }

    /// Logical size a sprite renders at for a `target` height, matching the
    /// integer pixel-scaling used by [`Self::draw_sprite_in_rect`] and
    /// accounting for transparent-padding trimming. Allocating exactly this
    /// size makes the sprite fill its rect with no centering padding, so tight
    /// icons align with adjacent text.
    pub fn rendered_sprite_size(&mut self, item_id: i32, target: f32, ppp: f32) -> egui::Vec2 {
        let sd = match get_asset_manager().get_object_sprite(item_id) {
            Some(s) => s,
            None => return egui::vec2(target, target),
        };
        let Some((_, _, tw, th)) =
            self.trimmed_region(sd.atlas_id, sd.x, sd.y, sd.width, sd.height)
        else {
            return egui::vec2(target, target);
        };
        let (w, h) = (tw.max(1) as f32, th.max(1) as f32);
        let raw = (target * ppp) / w.max(h);
        let scale = if raw >= 1.0 {
            raw.floor().max(1.0)
        } else {
            raw
        };
        egui::vec2(w * scale / ppp, h * scale / ppp)
    }

    /// Content-centering offset for an item, in native sprite pixels
    /// (`frame_center - content_center`). Cached per item. Returns zero for
    /// items whose visible pixels already fill/centre the frame.
    fn content_center_offset(&mut self, item_id: i32) -> egui::Vec2 {
        if let Some(off) = self.content_offsets.get(&item_id) {
            return *off;
        }
        // Only cache once resolvable (atlas loaded); otherwise retry next frame.
        match self.compute_content_offset(item_id) {
            Some(off) => {
                self.content_offsets.insert(item_id, off);
                off
            }
            None => egui::Vec2::ZERO,
        }
    }

    fn compute_content_offset(&self, item_id: i32) -> Option<egui::Vec2> {
        let sprite_data = get_asset_manager().get_object_sprite(item_id)?;
        let (w, h) = (sprite_data.width, sprite_data.height);
        if w < 4 || h < 4 {
            return None;
        }
        let atlas = self.get_atlas_image(sprite_data.atlas_id)?;
        Self::checked_region(
            sprite_data.x,
            sprite_data.y,
            w,
            h,
            atlas.width(),
            atlas.height(),
        )?;
        let (mut min_x, mut min_y, mut max_x, mut max_y) = (w, h, -1i32, -1i32);
        for dy in 0..h {
            for dx in 0..w {
                let px = atlas.get_pixel((sprite_data.x + dx) as u32, (sprite_data.y + dy) as u32);
                if px[3] > 0 {
                    min_x = min_x.min(dx);
                    min_y = min_y.min(dy);
                    max_x = max_x.max(dx);
                    max_y = max_y.max(dy);
                }
            }
        }
        if max_x < 0 {
            return None;
        }
        let content_cx = (min_x + max_x + 1) as f32 / 2.0;
        let content_cy = (min_y + max_y + 1) as f32 / 2.0;
        Some(egui::vec2(
            w as f32 / 2.0 - content_cx,
            h as f32 / 2.0 - content_cy,
        ))
    }

    /// Content-centering offset converted to display points for a given integer
    /// `scale`, rounded to whole physical pixels to keep the sprite crisp.
    fn content_offset_display(&mut self, item_id: i32, ui: &egui::Ui, scale: u32) -> egui::Vec2 {
        let off = self.content_center_offset(item_id);
        if off == egui::Vec2::ZERO {
            return egui::Vec2::ZERO;
        }
        let dpi_scale = ui.ctx().pixels_per_point();
        egui::vec2(
            (off.x * scale as f32).round() / dpi_scale,
            (off.y * scale as f32).round() / dpi_scale,
        )
    }

    /// Draw an outlined sprite with the same pixel-perfect integer scaling as
    /// [`draw_outlined_sprite_in_rect`], but multiplying the top image by `tint`.
    /// Used for the Live Feed dungeon portal icon so expired entries can dim the
    /// portal (grey tint) without painting a box overlay.
    pub fn draw_outlined_sprite_in_rect_tinted(
        &mut self,
        ui: &egui::Ui,
        item_id: i32,
        rect: Rect,
        tint: Color32,
    ) -> bool {
        if !ui.is_rect_visible(rect) {
            return true;
        }

        if let Some(icon) = Self::legacy_embed_icon(item_id) {
            return self.draw_outlined_embedded_icon_tinted(ui, icon, rect, tint);
        }

        self.ensure_dye_cache(ui.ctx(), item_id);

        let scale = self.compute_sprite_scale(item_id, ui, rect);
        if scale == 0 {
            return false;
        }

        if self.ensure_outlined_cache(ui.ctx(), item_id, scale) {
            let offset = self.content_offset_display(item_id, ui, scale);
            let slot = self.outlined_cache[&(item_id, scale)];
            let draw_rect = Self::centered_rect_for_size(ui, slot.size, rect, offset);
            ui.painter().image(
                self.outlined_atlas.texture_id(slot),
                draw_rect,
                slot.uv,
                tint,
            );
            count_draw_call();
            count_outlined_sprite();
            return true;
        }

        false
    }

    /// Draw a full-frame sprite fit to `rect` with a crisp 1px outline, used for
    /// portal icons whose art fills their 16px frame (e.g. Kogbold Steamworks).
    /// Integer scaling leaves these a step smaller than dome-style portals (The
    /// Nest, Plagued Nest) in the same cell, so they look undersized next to
    /// them. The native art is smoothly (Triangle) resized to a fractional
    /// target and the outline is baked at final resolution, so the outline stays
    /// an even 1px instead of the uneven doubling that fractional NEAREST
    /// upscaling of a pre-baked 1x sprite produces.
    pub fn draw_outlined_sprite_in_rect_fit_tinted(
        &mut self,
        ui: &egui::Ui,
        item_id: i32,
        rect: Rect,
        tint: Color32,
    ) -> bool {
        if !ui.is_rect_visible(rect) {
            return true;
        }

        if let Some(icon) = Self::legacy_embed_icon(item_id) {
            return self.draw_outlined_embedded_icon_tinted(ui, icon, rect, tint);
        }

        self.ensure_dye_cache(ui.ctx(), item_id);

        // Derive native dimensions from dye_cache or sprite metadata first so
        // cache hits in `outlined_fit_cache` render with zero CPU atlas access
        // even after idle eviction.
        let (nw, nh, sprite_atlas_id) = if let Some(entry) = self.dye_cache.get(&item_id) {
            (entry.width as f32, entry.height as f32, None)
        } else {
            let Some(sd) = get_asset_manager().get_object_sprite(item_id) else {
                return false;
            };
            if sd.width < 4 || sd.height < 4 {
                return false;
            }
            (sd.width as f32, sd.height as f32, Some(sd.atlas_id))
        };
        if nw < 1.0 || nh < 1.0 {
            return false;
        }

        // Fit the content into the cell leaving 1px each side for the outline
        // border baked below. Work in physical pixels for a crisp result.
        let dpi = ui.ctx().pixels_per_point();
        let avail_w = (rect.width() * dpi - 2.0).max(1.0);
        let avail_h = (rect.height() * dpi - 2.0).max(1.0);
        let factor = (avail_w / nw).min(avail_h / nh);
        let tw = (nw * factor).round().max(1.0) as u32;
        let th = (nh * factor).round().max(1.0) as u32;

        let key = (item_id, tw, th);
        if !self.outlined_fit_cache.contains_key(&key) {
            // Skip if dye data is expected but not yet composited (avoid baking
            // an undyed sprite permanently), matching ensure_outlined_cache.
            if !self.dye_cache.contains_key(&item_id)
                && get_asset_manager().get_item_dye_info(item_id).is_some()
            {
                return false;
            }
            let Some(native) = self.extract_sprite_image(item_id) else {
                if let Some(atlas_id) = sprite_atlas_id {
                    self.touch_or_request_atlas(ui.ctx(), atlas_id);
                }
                return false;
            };
            let resized =
                image::imageops::resize(&native, tw, th, image::imageops::FilterType::Triangle);
            let baked = Self::bake_outline(&resized);
            let color_image = ColorImage::from_rgba_unmultiplied(
                [baked.width() as usize, baked.height() as usize],
                baked.as_raw(),
            );
            let slot = self.outlined_atlas.insert(ui.ctx(), color_image);
            self.outlined_fit_cache.insert(key, slot);
        }

        let slot = self.outlined_fit_cache[&key];
        let draw_rect = Self::centered_rect_for_size(ui, slot.size, rect, egui::Vec2::ZERO);
        ui.painter().image(
            self.outlined_atlas.texture_id(slot),
            draw_rect,
            slot.uv,
            tint,
        );
        count_draw_call();
        count_outlined_sprite();
        true
    }

    /// Integer display scale for a native `sprite_w`x`sprite_h` sprite shown in
    /// `rect`, using the same pixel-perfect rule as [`Self::compute_sprite_scale`].
    fn integer_scale_for(sprite_w: f32, sprite_h: f32, ui: &egui::Ui, rect: Rect) -> u32 {
        if sprite_w < 1.0 || sprite_h < 1.0 {
            return 0;
        }
        let dpi_scale = ui.ctx().pixels_per_point();
        let physical_rect_w = rect.width() * dpi_scale;
        let physical_rect_h = rect.height() * dpi_scale;
        let raw_scale = (physical_rect_w / sprite_w).min(physical_rect_h / sprite_h);
        if raw_scale >= 1.0 {
            // Round (rather than floor) so icons with larger native dimensions
            // (e.g. Party 13x12) still scale up to visually fill the tab cell
            // instead of collapsing to 1x.
            (raw_scale.round() as u32).max(1)
        } else {
            1
        }
    }

    /// Draw an embedded icon with a baked 1px black outline (tab-header style).
    pub fn draw_outlined_embedded_icon(
        &mut self,
        ui: &egui::Ui,
        icon: EmbeddedIcon,
        rect: Rect,
    ) -> bool {
        self.draw_outlined_embedded_icon_tinted(ui, icon, rect, Color32::WHITE)
    }

    /// Like [`Self::draw_outlined_embedded_icon`] but scales the outlined
    /// texture fractionally to fill `rect` (preserving aspect ratio). Used by
    /// [`TabIconSprite::EmbeddedFilled`] so small PNG art doesn't render a size
    /// step below its neighbouring atlas icons.
    pub fn draw_outlined_embedded_icon_filled(
        &mut self,
        ui: &egui::Ui,
        icon: EmbeddedIcon,
        rect: Rect,
    ) -> bool {
        let Some((_, embedded_slot)) = self.ensure_embedded_icon(ui.ctx(), icon) else {
            return false;
        };
        let (nw, nh) = (embedded_slot.size[0] as f32, embedded_slot.size[1] as f32);
        // Bake the art at its final physical size, then outline it, so the
        // outline is exactly 1 physical pixel instead of being stretched with
        // the art.
        let dpi_scale = ui.ctx().pixels_per_point();
        let raw = ((rect.width() * dpi_scale) / nw).min((rect.height() * dpi_scale) / nh);
        if raw <= 0.0 {
            return false;
        }
        let tw = ((nw * raw).round() as u32).max(1);
        let th = ((nh * raw).round() as u32).max(1);
        if self.ensure_outlined_embedded_cache(ui.ctx(), icon, tw, th) {
            let slot = self.outlined_embedded_cache[&(icon, tw, th)];
            let draw_rect = Self::centered_rect_for_size(ui, slot.size, rect, egui::Vec2::ZERO);
            ui.painter().image(
                self.outlined_atlas.texture_id(slot),
                draw_rect,
                slot.uv,
                Color32::WHITE,
            );
            count_draw_call();
            count_outlined_sprite();
            return true;
        }
        false
    }

    /// Like [`Self::draw_outlined_embedded_icon`] but multiplies the icon by
    /// `tint`, so callers (e.g. dimmed mission objectives) can grey it out.
    pub fn draw_outlined_embedded_icon_tinted(
        &mut self,
        ui: &egui::Ui,
        icon: EmbeddedIcon,
        rect: Rect,
        tint: Color32,
    ) -> bool {
        let Some((_, embedded_slot)) = self.ensure_embedded_icon(ui.ctx(), icon) else {
            return false;
        };
        let (nw, nh) = (embedded_slot.size[0] as f32, embedded_slot.size[1] as f32);
        // Match the atlas outlined path (`compute_sprite_scale_ex`): floor the
        // raw scale rather than rounding, so legacy portal PNGs render the same
        // size as modern portal sprites in the same cell instead of a step larger.
        let scale = {
            let dpi_scale = ui.ctx().pixels_per_point();
            let raw = ((rect.width() * dpi_scale) / nw).min((rect.height() * dpi_scale) / nh);
            if raw >= 1.0 {
                raw.floor() as u32
            } else {
                0
            }
        };
        if scale == 0 {
            return false;
        }
        let tw = nw as u32 * scale;
        let th = nh as u32 * scale;
        if self.ensure_outlined_embedded_cache(ui.ctx(), icon, tw, th) {
            let slot = self.outlined_embedded_cache[&(icon, tw, th)];
            let draw_rect = Self::centered_rect_for_size(ui, slot.size, rect, egui::Vec2::ZERO);
            ui.painter().image(
                self.outlined_atlas.texture_id(slot),
                draw_rect,
                slot.uv,
                tint,
            );
            count_draw_call();
            count_outlined_sprite();
            return true;
        }
        false
    }

    /// Bake an embedded icon's outline at an exact art pixel size, so the
    /// outline stays a crisp 1 physical pixel after any fractional upscale.
    fn ensure_outlined_embedded_cache(
        &mut self,
        ctx: &egui::Context,
        icon: EmbeddedIcon,
        width: u32,
        height: u32,
    ) -> bool {
        let key = (icon, width, height);
        if self.outlined_embedded_cache.contains_key(&key) {
            return true;
        }
        if width == 0 || height == 0 {
            return false;
        }
        let Ok(image) = image::load_from_memory(icon.bytes()) else {
            return false;
        };
        let src = image.to_rgba8();
        if src.width() == 0 || src.height() == 0 {
            return false;
        }
        let scaled =
            image::imageops::resize(&src, width, height, image::imageops::FilterType::Nearest);
        let out = Self::bake_outline(&scaled);
        let color_image = ColorImage::from_rgba_unmultiplied(
            [out.width() as usize, out.height() as usize],
            out.as_raw(),
        );
        let slot = self.outlined_atlas.insert(ctx, color_image);
        self.outlined_embedded_cache.insert(key, slot);
        true
    }

    /// Draw a sheet+index sprite with a baked 1px black outline (tab-header style).
    pub fn draw_outlined_sprite_by_sheet(
        &mut self,
        ui: &egui::Ui,
        sheet_name: &'static str,
        index: i32,
        rect: Rect,
    ) -> bool {
        let sprite_data = match get_asset_manager().get_sprite(sheet_name, index) {
            Some(data) => data,
            None => return false,
        };
        if sprite_data.width < 4 || sprite_data.height < 4 {
            return false;
        }
        let scale = Self::integer_scale_for(
            sprite_data.width as f32,
            sprite_data.height as f32,
            ui,
            rect,
        );
        if scale == 0 {
            return false;
        }
        if self.ensure_outlined_sheet_cache(ui.ctx(), sheet_name, index, scale) {
            let slot = self.outlined_sheet_cache[&(sheet_name, index, scale)];
            let draw_rect = Self::centered_rect_for_size(ui, slot.size, rect, egui::Vec2::ZERO);
            ui.painter().image(
                self.outlined_atlas.texture_id(slot),
                draw_rect,
                slot.uv,
                Color32::WHITE,
            );
            count_draw_call();
            count_outlined_sprite();
            return true;
        }
        false
    }

    fn ensure_outlined_sheet_cache(
        &mut self,
        ctx: &egui::Context,
        sheet_name: &'static str,
        index: i32,
        scale: u32,
    ) -> bool {
        let key = (sheet_name, index, scale);
        if self.outlined_sheet_cache.contains_key(&key) {
            return true;
        }
        let sprite_data = match get_asset_manager().get_sprite(sheet_name, index) {
            Some(data) => data,
            None => return false,
        };
        if sprite_data.width < 4 || sprite_data.height < 4 {
            return false;
        }
        if !self.touch_or_request_atlas(ctx, sprite_data.atlas_id) {
            return false;
        }
        let atlas = match self.get_atlas_image(sprite_data.atlas_id) {
            Some(a) => a,
            None => return false,
        };
        let cropped = match Self::crop_atlas_region(
            sprite_data.atlas_id,
            atlas,
            sprite_data.x,
            sprite_data.y,
            sprite_data.width,
            sprite_data.height,
        ) {
            Some(image) => image,
            None => return false,
        };
        let scaled = image::imageops::resize(
            &cropped,
            cropped.width() * scale,
            cropped.height() * scale,
            image::imageops::FilterType::Nearest,
        );
        let out = Self::bake_outline(&scaled);
        let color_image = ColorImage::from_rgba_unmultiplied(
            [out.width() as usize, out.height() as usize],
            out.as_raw(),
        );
        let slot = self.outlined_atlas.insert(ctx, color_image);
        self.outlined_sheet_cache.insert(key, slot);
        true
    }

    /// Extract stack count from item name suffix (e.g., "Shard of the Advisor x32" -> ("Shard of the Advisor", 32)).
    /// Returns (base_name, stack_count) where stack_count is 0 if no suffix found.
    ///
    /// This is useful for items where RotMG uses different item IDs for each stack size,
    /// encoding the count in the item name itself.
    pub fn extract_stack_from_name(name: &str) -> (String, u8) {
        // Look for " x<number>" at the end of the name
        if let Some(idx) = name.rfind(" x") {
            let suffix = &name[idx + 2..];
            if let Ok(count) = suffix.parse::<u8>() {
                return (name[..idx].to_string(), count);
            }
        }
        (name.to_string(), 0)
    }

    /// Render a single item with consistent styling across all panels: dark
    /// background, sprite (falling back to the item ID), enchant dots, a shiny
    /// star, and a tooltip. `size` is the slot size in pixels (e.g. 28.0 for
    /// loot, 40.0 for vault); `stack_count` of 0 or 1 hides the count.
    /// Get the glow color for a given enchant count.
    /// Based on RotMG enchantment rarity colors:
    /// - 1 enchant = Green (Uncommon)
    /// - 2 enchants = Blue (Rare)  
    /// - 3 enchants = Purple (Legendary)
    /// - 4 enchants = Gold (Divine)
    pub fn enchant_glow_color(enchant_count: usize) -> Color32 {
        match enchant_count {
            1 => Color32::from_rgb(0, 255, 0),   // Green
            2 => Color32::from_rgb(0, 200, 255), // Blue
            3 => Color32::from_rgb(200, 0, 255), // Purple
            _ => Color32::from_rgb(255, 215, 0), // Gold
        }
    }

    /// Extract a sprite from the atlas as an RgbaImage.
    /// If the item has a dyed texture in the cache, returns that instead.
    /// Bake a 1px black contour outline around an already-integer-scaled RGBA
    /// sprite. Returns a new image padded by 1px on each side: transparent
    /// pixels adjacent to an opaque pixel become black, then the sprite is
    /// stamped on top (offset by 1,1).
    fn bake_outline(scaled: &RgbaImage) -> RgbaImage {
        Self::bake_outline_color(scaled, [0, 0, 0])
    }

    /// Like [`Self::bake_outline`] but the 1px contour uses `outline` (RGB)
    /// instead of black. Used to draw a colour-matched border around secret-stat
    /// glow sprites so the halo colour reads even against a dark row.
    fn bake_outline_color(scaled: &RgbaImage, outline: [u8; 3]) -> RgbaImage {
        let ssw = scaled.width();
        let ssh = scaled.height();
        let ow = ssw + 2;
        let oh = ssh + 2;
        let mut out = RgbaImage::new(ow, oh);

        for y in 0..oh {
            for x in 0..ow {
                let sx = x as i32 - 1;
                let sy = y as i32 - 1;

                let src_alpha = if sx >= 0 && sy >= 0 && (sx as u32) < ssw && (sy as u32) < ssh {
                    scaled.get_pixel(sx as u32, sy as u32)[3]
                } else {
                    0
                };

                if src_alpha > 0 {
                    continue;
                }

                let mut has_opaque_neighbor = false;
                for &(dx, dy) in &[
                    (-1i32, 0i32),
                    (1, 0),
                    (0, -1),
                    (0, 1),
                    (-1, -1),
                    (1, -1),
                    (-1, 1),
                    (1, 1),
                ] {
                    let nx = sx + dx;
                    let ny = sy + dy;
                    if nx >= 0 && ny >= 0 && (nx as u32) < ssw && (ny as u32) < ssh {
                        if scaled.get_pixel(nx as u32, ny as u32)[3] > 0 {
                            has_opaque_neighbor = true;
                            break;
                        }
                    }
                }

                if has_opaque_neighbor {
                    out.put_pixel(x, y, Rgba([outline[0], outline[1], outline[2], 255]));
                }
            }
        }

        for y in 0..ssh {
            for x in 0..ssw {
                let p = scaled.get_pixel(x, y);
                if p[3] > 0 {
                    out.put_pixel(x + 1, y + 1, *p);
                }
            }
        }

        out
    }

    fn extract_sprite_image(&self, item_id: i32) -> Option<RgbaImage> {
        // Return dye-composited image if available
        if let Some(entry) = self.dye_cache.get(&item_id) {
            return Some(entry.image.clone());
        }

        let sprite_data = get_asset_manager().get_object_sprite(item_id)?;

        if sprite_data.width < 4 || sprite_data.height < 4 {
            return None;
        }

        let atlas = self.get_atlas_image(sprite_data.atlas_id)?;
        self.atlas_last_used
            .borrow_mut()
            .insert(sprite_data.atlas_id, Instant::now());

        Self::crop_atlas_region(
            sprite_data.atlas_id,
            atlas,
            sprite_data.x,
            sprite_data.y,
            sprite_data.width,
            sprite_data.height,
        )
    }

    /// Bake a sprite with a 1px black outline at a given integer scale.
    /// The output is the sprite scaled up by `scale` with a 1px border of
    /// black around the opaque region (dilated at the scaled resolution).
    fn generate_outlined_image(&self, item_id: i32, scale: u32) -> Option<RgbaImage> {
        // Textile-pattern dyes composite directly at display scale so the 1px
        // outline is baked at final resolution (crisp), matching normal sprites.
        // Everything else uses the native sprite/solid-dye image scaled by `scale`.
        let scaled = if let Some(img) = self.composite_textile_dye(item_id, scale) {
            img
        } else {
            let src = self.extract_sprite_image(item_id)?;
            let sw = src.width();
            let sh = src.height();
            image::imageops::resize(
                &src,
                sw * scale,
                sh * scale,
                image::imageops::FilterType::Nearest,
            )
        };
        let ssw = scaled.width();
        let ssh = scaled.height();

        if ssw == 0 || ssh == 0 {
            return None;
        }

        Some(Self::bake_outline(&scaled))
    }

    /// Ensure the outlined cache has a baked texture for this item at the given scale.
    fn ensure_outlined_cache(&mut self, ctx: &egui::Context, item_id: i32, scale: u32) -> bool {
        let key = (item_id, scale);
        if self.outlined_cache.contains_key(&key) {
            return true;
        }

        // Don't cache if item has dye data but dye cache isn't populated yet.
        // For textile-pattern dyes, also require the base, mask, and pattern
        // atlases to be resident so `composite_textile_dye` doesn't fall back
        // to double-upscaling the pre-upscaled `dye_cache` image.
        if let Some(dye_info) = get_asset_manager().get_item_dye_info(item_id) {
            if !self.dye_cache.contains_key(&item_id) {
                return false;
            }
            if let realmhound_core::assets::DyeStyle::TextilePattern(pat) = dye_info.style {
                let mut ready = true;
                if let Some(sd) = get_asset_manager().get_object_sprite(item_id) {
                    ready &= self.touch_or_request_atlas(ctx, sd.atlas_id);
                }
                ready &= self.touch_or_request_atlas(ctx, dye_info.mask_sprite.atlas_id);
                ready &= self.touch_or_request_atlas(ctx, pat.atlas_id);
                if !ready {
                    return false;
                }
            }
        }

        if let Some(image) = self.generate_outlined_image(item_id, scale) {
            // Populate content_offsets while the CPU atlas is still resident so
            // later draws after idle eviction center identically.
            let _ = self.content_center_offset(item_id);
            let (w, h) = (image.width(), image.height());
            let color_image =
                ColorImage::from_rgba_unmultiplied([w as usize, h as usize], image.as_raw());
            let slot = self.outlined_atlas.insert(ctx, color_image);
            self.outlined_cache.insert(key, slot);
            true
        } else {
            if let Some(sd) = get_asset_manager().get_object_sprite(item_id) {
                self.touch_or_request_atlas(ctx, sd.atlas_id);
            }
            false
        }
    }

    /// Extract a direction-aware sprite from the atlas as an RgbaImage.
    /// If a char_dye_cache entry exists for this key, uses that instead.
    fn extract_directional_sprite_image(
        &self,
        sprite_id: i32,
        direction: i32,
        tex1: u32,
        tex2: u32,
    ) -> Option<RgbaImage> {
        let key: CharDyeCacheKey = (sprite_id, direction, tex1, tex2);
        if let Some(image) = self.char_dye_cache.get(&key) {
            return Some(image.clone());
        }

        let sprite_data =
            get_asset_manager().get_object_sprite_with_direction(sprite_id, direction)?;
        if sprite_data.width < 4 || sprite_data.height < 4 {
            return None;
        }
        let atlas = self.get_atlas_image(sprite_data.atlas_id)?;
        Self::crop_atlas_region(
            sprite_data.atlas_id,
            atlas,
            sprite_data.x,
            sprite_data.y,
            sprite_data.width,
            sprite_data.height,
        )
    }

    /// Bake a direction-aware sprite with a 1px outline at `scale`. `outline` is
    /// the RGB colour of the contour (black for normal sprites).
    fn generate_outlined_dir_image(
        &self,
        sprite_id: i32,
        direction: i32,
        scale: u32,
        tex1: u32,
        tex2: u32,
        outline: [u8; 3],
    ) -> Option<RgbaImage> {
        let src = self.extract_directional_sprite_image(sprite_id, direction, tex1, tex2)?;

        // Target size based on native sprite dimensions to avoid double-scaling
        // when the dye cache returns an already-upscaled image (textile patterns)
        let native = get_asset_manager().get_object_sprite_with_direction(sprite_id, direction)?;
        let target_w = native.width as u32 * scale;
        let target_h = native.height as u32 * scale;

        let scaled = if src.width() == target_w && src.height() == target_h {
            src
        } else {
            image::imageops::resize(
                &src,
                target_w,
                target_h,
                image::imageops::FilterType::Nearest,
            )
        };
        let ssw = scaled.width();
        let ssh = scaled.height();

        if ssw == 0 || ssh == 0 {
            return None;
        }

        Some(Self::bake_outline_color(&scaled, outline))
    }

    /// Ensure the direction-aware outlined cache has a baked texture.
    fn ensure_outlined_dir_cache(
        &mut self,
        ctx: &egui::Context,
        sprite_id: i32,
        direction: i32,
        scale: u32,
        tex1: u32,
        tex2: u32,
    ) -> bool {
        let key = (sprite_id, direction, scale, tex1, tex2);
        if self.outlined_dir_cache.contains_key(&key) {
            return true;
        }

        // Don't cache if dyes are requested but char_dye_cache isn't populated
        // (mask atlas may still be loading)
        if (tex1 != 0 || tex2 != 0)
            && !self
                .char_dye_cache
                .contains_key(&(sprite_id, direction, tex1, tex2))
        {
            return false;
        }

        if let Some(image) =
            self.generate_outlined_dir_image(sprite_id, direction, scale, tex1, tex2, [0, 0, 0])
        {
            let (w, h) = (image.width(), image.height());
            let color_image =
                ColorImage::from_rgba_unmultiplied([w as usize, h as usize], image.as_raw());
            let slot = self.char_outlined_atlas.insert(ctx, color_image);
            self.outlined_dir_cache.insert(key, slot);
            true
        } else {
            if let Some(sd) =
                get_asset_manager().get_object_sprite_with_direction(sprite_id, direction)
            {
                self.touch_or_request_atlas(ctx, sd.atlas_id);
            }
            false
        }
    }

    /// Ensure the direction-aware *colour-outlined* cache has a baked texture
    /// whose contour is `outline` instead of black.
    fn ensure_outlined_dir_glow_cache(
        &mut self,
        ctx: &egui::Context,
        sprite_id: i32,
        direction: i32,
        scale: u32,
        tex1: u32,
        tex2: u32,
        outline: Color32,
    ) -> bool {
        let rgb = ((outline.r() as u32) << 16) | ((outline.g() as u32) << 8) | (outline.b() as u32);
        let key = (sprite_id, direction, scale, tex1, tex2, rgb);
        if self.outlined_dir_glow_cache.contains_key(&key) {
            return true;
        }

        if (tex1 != 0 || tex2 != 0)
            && !self
                .char_dye_cache
                .contains_key(&(sprite_id, direction, tex1, tex2))
        {
            return false;
        }

        if let Some(image) = self.generate_outlined_dir_image(
            sprite_id,
            direction,
            scale,
            tex1,
            tex2,
            [outline.r(), outline.g(), outline.b()],
        ) {
            let (w, h) = (image.width(), image.height());
            let color_image =
                ColorImage::from_rgba_unmultiplied([w as usize, h as usize], image.as_raw());
            let slot = self.char_outlined_atlas.insert(ctx, color_image);
            self.outlined_dir_glow_cache.insert(key, slot);
            true
        } else {
            if let Some(sd) =
                get_asset_manager().get_object_sprite_with_direction(sprite_id, direction)
            {
                self.touch_or_request_atlas(ctx, sd.atlas_id);
            }
            false
        }
    }

    /// Generate a dye-composited image for items with mask + fill data.
    ///
    /// - **Solid-color dyes**: the dye RGB is blended into the mask area,
    ///   preserving the base sprite's luminance for shading.
    /// - **Textile patterns**: the pattern sprite is tiled across the mask
    ///   area, clipped to the base sprite's alpha.
    fn generate_dyed_image(&self, item_id: i32) -> Option<RgbaImage> {
        use realmhound_core::assets::DyeStyle;

        let mgr = get_asset_manager();
        let dye_info = mgr.get_item_dye_info(item_id)?;

        // Extract base sprite from atlas
        let sprite_data = mgr.get_object_sprite(item_id)?;
        let atlas = self.get_atlas_image(sprite_data.atlas_id)?;
        let base = Self::crop_atlas_region(
            sprite_data.atlas_id,
            atlas,
            sprite_data.x,
            sprite_data.y,
            sprite_data.width,
            sprite_data.height,
        )?;

        // Extract mask sprite from atlas
        let mask_atlas = self.get_atlas_image(dye_info.mask_sprite.atlas_id)?;
        let mask = Self::crop_atlas_region(
            dye_info.mask_sprite.atlas_id,
            mask_atlas,
            dye_info.mask_sprite.x,
            dye_info.mask_sprite.y,
            dye_info.mask_sprite.width,
            dye_info.mask_sprite.height,
        )?;

        let mut result = base.clone();
        let w = base.width().min(mask.width());
        let h = base.height().min(mask.height());
        if w == 0 || h == 0 {
            return None;
        }

        match dye_info.style {
            DyeStyle::SolidColor(cr, cg, cb) => {
                for y in 0..h {
                    for x in 0..w {
                        let mp = mask.get_pixel(x, y);
                        if mp[3] > 0 {
                            let bp = base.get_pixel(x, y);
                            if bp[3] > 0 {
                                // Use mask alpha as brightness
                                let intensity = mp[3] as f32 / 255.0;
                                result.put_pixel(
                                    x,
                                    y,
                                    Rgba([
                                        (cr as f32 * intensity) as u8,
                                        (cg as f32 * intensity) as u8,
                                        (cb as f32 * intensity) as u8,
                                        bp[3],
                                    ]),
                                );
                            }
                        }
                    }
                }
            }
            DyeStyle::TextilePattern(_) => {
                // Composite at a fixed upscale for the dye cache (used by the
                // non-outlined draw path). The outlined tile path composites at
                // display scale instead - see generate_outlined_image.
                let up = (40u32 / w.max(h)).max(2);
                return self.composite_textile_dye(item_id, up);
            }
        }

        Some(result)
    }

    /// Composite a textile-pattern dye at integer upscale `up`: the base + mask
    /// are nearest-scaled to `native * up` and the pattern is tiled across the
    /// masked area at native resolution. Returns `None` for non-textile items.
    fn composite_textile_dye(&self, item_id: i32, up: u32) -> Option<RgbaImage> {
        use realmhound_core::assets::DyeStyle;

        let mgr = get_asset_manager();
        let dye_info = mgr.get_item_dye_info(item_id)?;
        let pat_sprite = match &dye_info.style {
            DyeStyle::TextilePattern(p) => p,
            _ => return None,
        };

        let sprite_data = mgr.get_object_sprite(item_id)?;
        let atlas = self.get_atlas_image(sprite_data.atlas_id)?;
        let base = Self::crop_atlas_region(
            sprite_data.atlas_id,
            atlas,
            sprite_data.x,
            sprite_data.y,
            sprite_data.width,
            sprite_data.height,
        )?;

        let mask_atlas = self.get_atlas_image(dye_info.mask_sprite.atlas_id)?;
        let mask = Self::crop_atlas_region(
            dye_info.mask_sprite.atlas_id,
            mask_atlas,
            dye_info.mask_sprite.x,
            dye_info.mask_sprite.y,
            dye_info.mask_sprite.width,
            dye_info.mask_sprite.height,
        )?;

        let pat_atlas = self.get_atlas_image(pat_sprite.atlas_id)?;
        let pattern = Self::crop_atlas_region(
            pat_sprite.atlas_id,
            pat_atlas,
            pat_sprite.x,
            pat_sprite.y,
            pat_sprite.width,
            pat_sprite.height,
        )?;
        let pw = pattern.width();
        let ph = pattern.height();

        let w = base.width().min(mask.width());
        let h = base.height().min(mask.height());
        if pw == 0 || ph == 0 || w == 0 || h == 0 {
            return None;
        }

        let up = up.max(1);
        let cw = w * up;
        let ch = h * up;

        let scaled_base =
            image::imageops::resize(&base, cw, ch, image::imageops::FilterType::Nearest);
        let scaled_mask =
            image::imageops::resize(&mask, cw, ch, image::imageops::FilterType::Nearest);

        let mut canvas = scaled_base.clone();
        for cy in 0..ch {
            for cx in 0..cw {
                if scaled_mask.get_pixel(cx, cy)[3] > 0 {
                    let bp = scaled_base.get_pixel(cx, cy);
                    if bp[3] > 0 {
                        let pp = pattern.get_pixel(cx % pw, cy % ph);
                        canvas.put_pixel(cx, cy, Rgba([pp[0], pp[1], pp[2], bp[3]]));
                    }
                }
            }
        }

        Some(canvas)
    }

    /// Ensure the dye cache contains a composited CPU image for this item
    /// (if it has dye data). Returns `true` if a dyed image is available.
    ///
    /// GPU texture packing into `raw_atlas` is deferred until un-outlined
    /// drawing actually needs it, avoiding unused GL textures for outlined
    /// items. Negative caching (`non_dye_ids`) checks `get_item_dye_info`
    /// directly so an evicted CPU atlas can never poison the negative cache.
    fn ensure_dye_cache(&mut self, ctx: &egui::Context, item_id: i32) -> bool {
        if self.dye_cache.contains_key(&item_id) {
            return true;
        }
        if self.non_dye_ids.contains(&item_id) {
            return false;
        }

        let mgr = get_asset_manager();
        let Some(dye_info) = mgr.get_item_dye_info(item_id) else {
            if mgr.is_loaded() {
                self.non_dye_ids.insert(item_id);
            }
            return false;
        };

        // Ensure all required CPU atlases are resident (or trigger async reload).
        let mut ready = true;
        if let Some(sd) = mgr.get_object_sprite(item_id) {
            ready &= self.touch_or_request_atlas(ctx, sd.atlas_id);
        }
        ready &= self.touch_or_request_atlas(ctx, dye_info.mask_sprite.atlas_id);
        if let realmhound_core::assets::DyeStyle::TextilePattern(pat) = dye_info.style {
            ready &= self.touch_or_request_atlas(ctx, pat.atlas_id);
        }
        if !ready {
            return false;
        }

        if let Some(image) = self.generate_dyed_image(item_id) {
            let (w, h) = (image.width(), image.height());
            self.dye_cache.insert(
                item_id,
                DyeCacheEntry {
                    slot: None,
                    image,
                    width: w,
                    height: h,
                },
            );
            true
        } else {
            false
        }
    }

    /// Generate a dye-composited image for a character sprite.
    ///
    /// Character masks use three channels:
    /// - **Red + Alpha** (r > 0 && a > 0): large cloth / clothing region, filled with tex1
    /// - **Green + Alpha** (g > 0 && a > 0): small cloth / accessory region, filled with tex2
    /// - Alpha = 0 means "don't dye" regardless of R/G values.
    ///
    /// Both solid-color dyes and textile patterns are supported, same as items.
    fn generate_character_dyed_image(
        &self,
        sprite_id: i32,
        direction: i32,
        tex1: u32,
        tex2: u32,
    ) -> Option<RgbaImage> {
        use realmhound_core::assets::DyeStyle;

        let mgr = get_asset_manager();
        let dye_info = mgr.get_character_dye_info(sprite_id, direction, tex1, tex2)?;

        // Get the base character sprite
        let sprite_data = mgr.get_object_sprite_with_direction(sprite_id, direction)?;
        let atlas = self.get_atlas_image(sprite_data.atlas_id)?;
        let base = Self::crop_atlas_region(
            sprite_data.atlas_id,
            atlas,
            sprite_data.x,
            sprite_data.y,
            sprite_data.width,
            sprite_data.height,
        )?;

        // Get the mask from characters_masks atlas (atlas 3)
        let mask_atlas = self.get_atlas_image(dye_info.mask_sprite.atlas_id)?;
        let mask = Self::crop_atlas_region(
            dye_info.mask_sprite.atlas_id,
            mask_atlas,
            dye_info.mask_sprite.x,
            dye_info.mask_sprite.y,
            dye_info.mask_sprite.width,
            dye_info.mask_sprite.height,
        )?;

        let w = base.width().min(mask.width());
        let h = base.height().min(mask.height());
        if w == 0 || h == 0 {
            return None;
        }

        // Check if any channel needs textile upscaling
        let needs_textile = matches!(&dye_info.clothing, Some(DyeStyle::TextilePattern(_)))
            || matches!(&dye_info.accessory, Some(DyeStyle::TextilePattern(_)));

        if needs_textile {
            // Upscale for tiled textile patterns (same approach as item dyes)
            let target_size = 40u32;
            let up = (target_size / w.max(h)).max(2);
            let cw = w * up;
            let ch = h * up;

            let scaled_base =
                image::imageops::resize(&base, cw, ch, image::imageops::FilterType::Nearest);
            let scaled_mask =
                image::imageops::resize(&mask, cw, ch, image::imageops::FilterType::Nearest);

            // Load textile pattern tiles if needed
            let clothing_pattern =
                if let Some(DyeStyle::TextilePattern(ref pat)) = dye_info.clothing {
                    let pat_atlas = self.get_atlas_image(pat.atlas_id)?;
                    Self::crop_atlas_region(
                        pat.atlas_id,
                        pat_atlas,
                        pat.x,
                        pat.y,
                        pat.width,
                        pat.height,
                    )
                } else {
                    None
                };
            let accessory_pattern =
                if let Some(DyeStyle::TextilePattern(ref pat)) = dye_info.accessory {
                    let pat_atlas = self.get_atlas_image(pat.atlas_id)?;
                    Self::crop_atlas_region(
                        pat.atlas_id,
                        pat_atlas,
                        pat.x,
                        pat.y,
                        pat.width,
                        pat.height,
                    )
                } else {
                    None
                };

            let mut canvas = scaled_base.clone();

            for cy in 0..ch {
                for cx in 0..cw {
                    let mp = scaled_mask.get_pixel(cx, cy);
                    let bp = scaled_base.get_pixel(cx, cy);
                    if bp[3] == 0 {
                        continue;
                    }

                    // Use the dominant channel only (red vs green).
                    // Threshold > 30 filters PNG compression artifacts (real values are 133+)
                    if mp[3] > 0 {
                        let red = mp[0];
                        let green = mp[1];

                        if red > green && red > 30 {
                            // Clothing (tex1) - red channel dominant
                            if let Some(ref pat) = clothing_pattern {
                                let pw = pat.width();
                                let ph = pat.height();
                                if pw > 0 && ph > 0 {
                                    let pp = pat.get_pixel(cx % pw, cy % ph);
                                    canvas.put_pixel(cx, cy, Rgba([pp[0], pp[1], pp[2], bp[3]]));
                                }
                            } else if let Some(DyeStyle::SolidColor(cr, cg, cb)) = dye_info.clothing
                            {
                                let intensity = red as f32 / 255.0;
                                canvas.put_pixel(
                                    cx,
                                    cy,
                                    Rgba([
                                        (cr as f32 * intensity) as u8,
                                        (cg as f32 * intensity) as u8,
                                        (cb as f32 * intensity) as u8,
                                        bp[3],
                                    ]),
                                );
                            }
                        } else if green > red && green > 30 {
                            // Accessory (tex2) - green channel dominant
                            if let Some(ref pat) = accessory_pattern {
                                let pw = pat.width();
                                let ph = pat.height();
                                if pw > 0 && ph > 0 {
                                    let pp = pat.get_pixel(cx % pw, cy % ph);
                                    canvas.put_pixel(cx, cy, Rgba([pp[0], pp[1], pp[2], bp[3]]));
                                }
                            } else if let Some(DyeStyle::SolidColor(cr, cg, cb)) =
                                dye_info.accessory
                            {
                                let intensity = green as f32 / 255.0;
                                canvas.put_pixel(
                                    cx,
                                    cy,
                                    Rgba([
                                        (cr as f32 * intensity) as u8,
                                        (cg as f32 * intensity) as u8,
                                        (cb as f32 * intensity) as u8,
                                        bp[3],
                                    ]),
                                );
                            }
                        }
                    }
                }
            }
            return Some(canvas);
        }

        // No textile patterns - work at native resolution
        let mut result = base.clone();

        for y in 0..h {
            for x in 0..w {
                let mp = mask.get_pixel(x, y);
                let bp = base.get_pixel(x, y);
                if bp[3] == 0 {
                    continue;
                }

                // Use the dominant channel only (red vs green)
                if mp[3] > 0 {
                    let red = mp[0];
                    let green = mp[1];

                    if red > green && red > 30 {
                        // Clothing (tex1) - red channel dominant
                        if let Some(DyeStyle::SolidColor(cr, cg, cb)) = dye_info.clothing {
                            let intensity = red as f32 / 255.0;
                            result.put_pixel(
                                x,
                                y,
                                Rgba([
                                    (cr as f32 * intensity) as u8,
                                    (cg as f32 * intensity) as u8,
                                    (cb as f32 * intensity) as u8,
                                    bp[3],
                                ]),
                            );
                        }
                    } else if green > red && green > 30 {
                        // Accessory (tex2) - green channel dominant
                        if let Some(DyeStyle::SolidColor(cr, cg, cb)) = dye_info.accessory {
                            let intensity = green as f32 / 255.0;
                            result.put_pixel(
                                x,
                                y,
                                Rgba([
                                    (cr as f32 * intensity) as u8,
                                    (cg as f32 * intensity) as u8,
                                    (cb as f32 * intensity) as u8,
                                    bp[3],
                                ]),
                            );
                        }
                    }
                }
            }
        }

        Some(result)
    }

    /// Ensure the character dye cache contains a composited texture for this
    /// sprite+direction+tex combination.  Returns `true` if available.
    fn ensure_char_dye_cache(
        &mut self,
        ctx: &egui::Context,
        sprite_id: i32,
        direction: i32,
        tex1: u32,
        tex2: u32,
    ) -> bool {
        let key: CharDyeCacheKey = (sprite_id, direction, tex1, tex2);
        if self.char_dye_cache.contains_key(&key) {
            return true;
        }

        let mgr = get_asset_manager();
        let Some(dye_info) = mgr.get_character_dye_info(sprite_id, direction, tex1, tex2) else {
            return false;
        };

        let mut ready = self.touch_or_request_atlas(ctx, 3);
        if let Some(sd) = mgr.get_object_sprite_with_direction(sprite_id, direction) {
            ready &= self.touch_or_request_atlas(ctx, sd.atlas_id);
        }
        if let Some(realmhound_core::assets::DyeStyle::TextilePattern(pat)) = dye_info.clothing {
            ready &= self.touch_or_request_atlas(ctx, pat.atlas_id);
        }
        if let Some(realmhound_core::assets::DyeStyle::TextilePattern(pat)) = dye_info.accessory {
            ready &= self.touch_or_request_atlas(ctx, pat.atlas_id);
        }
        if !ready {
            return false;
        }

        if let Some(image) = self.generate_character_dyed_image(sprite_id, direction, tex1, tex2) {
            if self.char_dye_cache.len() >= 1024 {
                self.char_dye_cache.clear();
            }
            self.char_dye_cache.insert(key, image);
            true
        } else {
            false
        }
    }

    /// Draw a character sprite with dye/cloth compositing and a contour outline.
    ///
    /// Combines dye compositing with the 1px outline border used in loot feed.
    pub fn draw_dyed_outlined_character_sprite(
        &mut self,
        ui: &egui::Ui,
        sprite_id: i32,
        rect: Rect,
        direction: i32,
        tex1: u32,
        tex2: u32,
    ) -> bool {
        self.draw_dyed_outlined_character_sprite_overlay(
            ui, sprite_id, rect, direction, tex1, tex2, None,
        )
    }

    /// Same as [`draw_dyed_outlined_character_sprite`] but paints a second,
    /// silhouette-masked pass tinted with `overlay` on top (draws a
    /// #ff0000 @50% "close call" overlay this way). The image tint multiplies the
    /// texture, so transparent pixels stay transparent and only the sprite body
    /// takes the colour.
    pub fn draw_dyed_outlined_character_sprite_overlay(
        &mut self,
        ui: &egui::Ui,
        sprite_id: i32,
        rect: Rect,
        direction: i32,
        tex1: u32,
        tex2: u32,
        overlay: Option<Color32>,
    ) -> bool {
        if !ui.is_rect_visible(rect) {
            return false;
        }
        // Ensure char dye cache if dyes are set
        if tex1 != 0 || tex2 != 0 {
            self.ensure_char_dye_cache(ui.ctx(), sprite_id, direction, tex1, tex2);
        }

        let sprite_data =
            match get_asset_manager().get_object_sprite_with_direction(sprite_id, direction) {
                Some(data) => data,
                None => return false,
            };
        if sprite_data.width < 4 || sprite_data.height < 4 {
            return false;
        }

        let dpi_scale = ui.ctx().pixels_per_point();
        let sprite_w = sprite_data.width as f32;
        let sprite_h = sprite_data.height as f32;
        let physical_rect_w = rect.width() * dpi_scale;
        let physical_rect_h = rect.height() * dpi_scale;
        let raw_scale = (physical_rect_w / sprite_w).min(physical_rect_h / sprite_h);
        let scale = if raw_scale >= 1.0 {
            raw_scale.floor() as u32
        } else {
            1
        };
        let scale = scale.max(1);

        if self.ensure_outlined_dir_cache(ui.ctx(), sprite_id, direction, scale, tex1, tex2) {
            let slot = self.outlined_dir_cache[&(sprite_id, direction, scale, tex1, tex2)];
            let draw_rect = Self::centered_rect_for_size(ui, slot.size, rect, egui::Vec2::ZERO);
            let tex_id = self.char_outlined_atlas.texture_id(slot);
            ui.painter()
                .image(tex_id, draw_rect, slot.uv, Color32::WHITE);
            if let Some(tint) = overlay {
                ui.painter().image(tex_id, draw_rect, slot.uv, tint);
            }
            count_draw_call();
            count_outlined_sprite();
            return true;
        }

        false
    }

    /// Draw a dyed directional character sprite with a soft colored glow halo
    /// behind it (gold for "Lone fighter", purple for "Last hero standing").
    /// Mirrors the enchant weapon-glow look but built from the character
    /// silhouette. Returns whether the sprite was drawn.
    pub fn draw_dyed_outlined_character_sprite_glow(
        &mut self,
        ui: &egui::Ui,
        sprite_id: i32,
        rect: Rect,
        direction: i32,
        tex1: u32,
        tex2: u32,
        glow_color: Color32,
        glow_size: u8,
        overlay: Option<Color32>,
    ) -> bool {
        if !ui.is_rect_visible(rect) {
            return false;
        }
        if tex1 != 0 || tex2 != 0 {
            self.ensure_char_dye_cache(ui.ctx(), sprite_id, direction, tex1, tex2);
        }

        let sprite_data =
            match get_asset_manager().get_object_sprite_with_direction(sprite_id, direction) {
                Some(data) => data,
                None => return false,
            };
        if sprite_data.width < 4 || sprite_data.height < 4 {
            return false;
        }

        let dpi_scale = ui.ctx().pixels_per_point();
        let sprite_w = sprite_data.width as f32;
        let sprite_h = sprite_data.height as f32;
        let physical_rect_w = rect.width() * dpi_scale;
        let physical_rect_h = rect.height() * dpi_scale;
        let raw_scale = (physical_rect_w / sprite_w).min(physical_rect_h / sprite_h);
        let target_size = (sprite_w.max(sprite_h) * raw_scale.max(1.0)) as u32;

        // Generate + cache the glow halo, keyed by pose + dye + colour so it never
        // collides with an item glow or another character pose.
        let key: CharGlowCacheKey = (
            sprite_id,
            direction,
            tex1,
            tex2,
            ((glow_color.r() as u32) << 16)
                | ((glow_color.g() as u32) << 8)
                | (glow_color.b() as u32),
            glow_size,
            target_size,
        );
        let dye_ready = (tex1 == 0 && tex2 == 0)
            || self
                .char_dye_cache
                .contains_key(&(sprite_id, direction, tex1, tex2));
        if dye_ready && !self.char_glow_cache.contains_key(&key) {
            if let Some(src) =
                self.extract_directional_sprite_image(sprite_id, direction, tex1, tex2)
            {
                if let Some(color_image) =
                    Self::build_glow_image(&src, glow_color, glow_size, target_size, 60.0)
                {
                    let slot = self.char_glow_atlas.insert(ui.ctx(), color_image);
                    self.char_glow_cache.insert(key, slot);
                }
            } else {
                self.touch_or_request_atlas(ui.ctx(), sprite_data.atlas_id);
            }
        }

        // Draw the glow behind, sized to the sprite's centered draw rect.
        if let Some(&slot) = self.char_glow_cache.get(&key) {
            let scale = if raw_scale >= 1.0 {
                raw_scale.floor()
            } else {
                raw_scale
            };
            let scaled_w = (sprite_w * scale) / dpi_scale;
            let scaled_h = (sprite_h * scale) / dpi_scale;
            let sprite_rect = Rect::from_center_size(rect.center(), egui::vec2(scaled_w, scaled_h));
            let padding = glow_size as f32;
            let expanded = sprite_rect.expand(padding);
            ui.painter().image(
                self.char_glow_atlas.texture_id(slot),
                expanded,
                slot.uv,
                Color32::WHITE,
            );
        }

        // Draw the character sprite on top, using a contour outline tinted to the
        // glow colour so the halo reads even against dark rows.
        self.draw_dyed_outlined_character_sprite_colored_outline(
            ui, sprite_id, rect, direction, tex1, tex2, overlay, glow_color,
        )
    }

    /// Same as [`Self::draw_dyed_outlined_character_sprite_overlay`] but the 1px
    /// contour is baked in `outline` instead of black. Used by the secret-stat
    /// glow path to colour-match the sprite border to its halo.
    pub fn draw_dyed_outlined_character_sprite_colored_outline(
        &mut self,
        ui: &egui::Ui,
        sprite_id: i32,
        rect: Rect,
        direction: i32,
        tex1: u32,
        tex2: u32,
        overlay: Option<Color32>,
        outline: Color32,
    ) -> bool {
        if !ui.is_rect_visible(rect) {
            return false;
        }
        if tex1 != 0 || tex2 != 0 {
            self.ensure_char_dye_cache(ui.ctx(), sprite_id, direction, tex1, tex2);
        }

        let sprite_data =
            match get_asset_manager().get_object_sprite_with_direction(sprite_id, direction) {
                Some(data) => data,
                None => return false,
            };
        if sprite_data.width < 4 || sprite_data.height < 4 {
            return false;
        }

        let dpi_scale = ui.ctx().pixels_per_point();
        let sprite_w = sprite_data.width as f32;
        let sprite_h = sprite_data.height as f32;
        let physical_rect_w = rect.width() * dpi_scale;
        let physical_rect_h = rect.height() * dpi_scale;
        let raw_scale = (physical_rect_w / sprite_w).min(physical_rect_h / sprite_h);
        let scale = if raw_scale >= 1.0 {
            raw_scale.floor() as u32
        } else {
            1
        };
        let scale = scale.max(1);

        if self.ensure_outlined_dir_glow_cache(
            ui.ctx(),
            sprite_id,
            direction,
            scale,
            tex1,
            tex2,
            outline,
        ) {
            let rgb =
                ((outline.r() as u32) << 16) | ((outline.g() as u32) << 8) | (outline.b() as u32);
            let slot =
                self.outlined_dir_glow_cache[&(sprite_id, direction, scale, tex1, tex2, rgb)];
            let draw_rect = Self::centered_rect_for_size(ui, slot.size, rect, egui::Vec2::ZERO);
            let tex_id = self.char_outlined_atlas.texture_id(slot);
            ui.painter()
                .image(tex_id, draw_rect, slot.uv, Color32::WHITE);
            if let Some(tint) = overlay {
                ui.painter().image(tex_id, draw_rect, slot.uv, tint);
            }
            count_draw_call();
            count_outlined_sprite();
            return true;
        }

        // Fall back to the black-outline path if the coloured bake isn't ready.
        self.draw_dyed_outlined_character_sprite_overlay(
            ui, sprite_id, rect, direction, tex1, tex2, overlay,
        )
    }

    /// Generate a glowed sprite texture at target display size.
    ///
    /// This replicates ImageBuffer.getOutlinedIconWithGlow():
    /// 1. Scale sprite to target size (pixel-perfect nearest-neighbor)
    /// 2. Detect edges to find sprite contour
    /// 3. Create smooth glow around the edge
    /// 4. Mask glow where sprite has alpha
    ///
    /// Note: Generates ONLY the glow effect (no outline, no sprite).
    /// Outline is drawn separately at render time for thin lines.
    fn generate_glow_image(
        &self,
        item_id: i32,
        glow_color: Color32,
        glow_size: u8,
        target_size: u32,
    ) -> Option<ColorImage> {
        let sprite = self.extract_sprite_image(item_id)?;
        Self::build_glow_image(&sprite, glow_color, glow_size, target_size, 60.0)
    }

    /// Fast exact silhouette glow image builder (byte-for-byte identical to the
    /// Euclidean distance spread, using a compact alpha mask and precomputed disk
    /// offsets instead of 4 full RgbaImages and per-pixel sqrt).
    fn build_glow_image(
        sprite: &RgbaImage,
        glow_color: Color32,
        glow_size: u8,
        target_size: u32,
        peak_alpha: f32,
    ) -> Option<ColorImage> {
        let (native_w, native_h) = (sprite.width(), sprite.height());
        if native_w < 4 || native_h < 4 || glow_size == 0 {
            return None;
        }

        let scale = target_size as f32 / native_w.max(native_h) as f32;
        let scaled_w = (native_w as f32 * scale).round() as usize;
        let scaled_h = (native_h as f32 * scale).round() as usize;
        if scaled_w == 0 || scaled_h == 0 {
            return None;
        }

        let padding = glow_size as usize;
        let w = scaled_w + padding * 2;
        let h = scaled_h + padding * 2;

        // Step 1: Nearest-neighbor alpha mask of the padded sprite (1 byte/pixel).
        let src_raw = sprite.as_raw();
        let src_w = native_w as usize;
        let src_h = native_h as usize;
        let mut base_alpha = vec![0u8; w * h];
        let x_ratio = src_w as f32 / scaled_w as f32;
        let y_ratio = src_h as f32 / scaled_h as f32;
        for y in 0..scaled_h {
            let sy = (((y as f32 + 0.5) * y_ratio) as usize).min(src_h - 1);
            let dst_row = (y + padding) * w + padding;
            let src_row = sy * src_w;
            for x in 0..scaled_w {
                let sx = (((x as f32 + 0.5) * x_ratio) as usize).min(src_w - 1);
                base_alpha[dst_row + x] = src_raw[(src_row + sx) * 4 + 3];
            }
        }

        // Step 2: Precompute exact Euclidean disk offsets & alpha falloff once.
        let glow_size_i = glow_size as i32;
        let max_dist_sq = glow_size_i * glow_size_i;
        let max_dist = glow_size as f32;
        let mut disk: Vec<(i32, i32, u8)> = Vec::new();
        for dy in -glow_size_i..=glow_size_i {
            for dx in -glow_size_i..=glow_size_i {
                let dist_sq = dx * dx + dy * dy;
                if dist_sq <= max_dist_sq {
                    let dist = (dist_sq as f32).sqrt();
                    let a = ((1.0 - dist / max_dist) * peak_alpha) as u8;
                    if a > 0 {
                        disk.push((dx, dy, a));
                    }
                }
            }
        }

        // Step 3: Detect transparent pixels adjacent to opaque pixels and spread glow.
        let mut glow_alpha = vec![0u8; w * h];
        for y in 1..(h - 1) {
            let row = y * w;
            for x in 1..(w - 1) {
                let idx = row + x;
                if base_alpha[idx] == 0
                    && (base_alpha[idx + 1] > 0
                        || base_alpha[idx - 1] > 0
                        || base_alpha[idx + w] > 0
                        || base_alpha[idx - w] > 0)
                {
                    let xi = x as i32;
                    let yi = y as i32;
                    for &(dx, dy, a) in &disk {
                        let nx = xi + dx;
                        let ny = yi + dy;
                        if nx >= 0 && ny >= 0 && (nx as usize) < w && (ny as usize) < h {
                            let nidx = ny as usize * w + nx as usize;
                            if a > glow_alpha[nidx] {
                                glow_alpha[nidx] = a;
                            }
                        }
                    }
                }
            }
        }

        // Step 4: Mask out interior sprite pixels and build RGBA ColorImage directly.
        let glow_r = glow_color.r();
        let glow_g = glow_color.g();
        let glow_b = glow_color.b();
        let mut pixels = vec![Color32::TRANSPARENT; w * h];
        for i in 0..(w * h) {
            if base_alpha[i] == 0 {
                let a = glow_alpha[i];
                if a > 0 {
                    pixels[i] = Color32::from_rgba_unmultiplied(glow_r, glow_g, glow_b, a);
                }
            }
        }

        Some(ColorImage {
            size: [w, h],
            source_size: egui::vec2(w as f32, h as f32),
            pixels,
        })
    }

    /// Draw a glowed sprite in the given rect.
    /// Returns true if drawn successfully.
    ///
    /// Draws item sprite with glow effect:
    /// 1. Glow texture (generated at target size, smooth)
    /// 2. Black outline via offset sprites (thin, at display resolution)
    /// 3. Regular sprite on top
    fn draw_glowed_sprite(
        &mut self,
        ctx: &egui::Context,
        ui: &egui::Ui,
        item_id: i32,
        rect: Rect,
        glow_color: Color32,
        glow_size: u8,
    ) -> bool {
        let sprite_data = match get_asset_manager().get_object_sprite(item_id) {
            Some(data) => data,
            None => return false,
        };

        // Pixel-perfect scaling accounting for DPI
        let dpi_scale = ui.ctx().pixels_per_point();
        let sprite_w = sprite_data.width as f32;
        let sprite_h = sprite_data.height as f32;
        let physical_rect_w = rect.width() * dpi_scale;
        let physical_rect_h = rect.height() * dpi_scale;
        let raw_scale = (physical_rect_w / sprite_w).min(physical_rect_h / sprite_h);
        let physical_scale = if raw_scale >= 1.0 {
            raw_scale.floor()
        } else {
            raw_scale
        };
        let scaled_w = (sprite_w * physical_scale) / dpi_scale;
        let scaled_h = (sprite_h * physical_scale) / dpi_scale;
        let content_off = self.content_offset_display(item_id, ui, physical_scale as u32);
        let sprite_rect =
            Rect::from_center_size(rect.center() + content_off, egui::vec2(scaled_w, scaled_h));

        // Target size for glow generation
        let target_size = (sprite_w * physical_scale) as u32;
        let key: GlowCacheKey = (
            item_id,
            ((glow_color.r() as u32) << 16)
                | ((glow_color.g() as u32) << 8)
                | (glow_color.b() as u32),
            glow_size,
            target_size,
        );

        if !self.glow_cache.contains_key(&key) {
            if let Some(color_image) =
                self.generate_glow_image(item_id, glow_color, glow_size, target_size)
            {
                let slot = self.glow_atlas.insert(ctx, color_image);
                self.glow_cache.insert(key, slot);
            } else {
                self.touch_or_request_atlas(ctx, sprite_data.atlas_id);
            }
        }

        // 1. Draw glow texture from dynamic glow atlas
        if let Some(&slot) = self.glow_cache.get(&key) {
            let padding = glow_size as f32;
            let expanded_rect = sprite_rect.expand(padding);
            ui.painter().image(
                self.glow_atlas.texture_id(slot),
                expanded_rect,
                slot.uv,
                Color32::WHITE,
            );
        }

        // 2+3. Draw baked outlined sprite (ensures dye cache & reload internally)
        self.ensure_dye_cache(ctx, item_id);
        let scale = physical_scale as u32;
        if scale > 0 && self.ensure_outlined_cache(ctx, item_id, scale) {
            let slot = self.outlined_cache[&(item_id, scale)];
            let draw_rect = Self::centered_rect_for_size(ui, slot.size, rect, content_off);
            ui.painter().image(
                self.outlined_atlas.texture_id(slot),
                draw_rect,
                slot.uv,
                Color32::WHITE,
            );
            count_draw_call();
            count_outlined_sprite();
            return true;
        }

        self.glow_cache.contains_key(&key)
    }

    /// Render an item tile (fixed 38px) with name resolution, shiny detection,
    /// and stack-count extraction, delegating to [`render_item_slot`] for the
    /// drawing. `raw_name` overrides the name unless it is `None` or starts with
    /// "Unknown (", in which case the name is re-resolved from the asset manager.
    pub fn render_item_tile(
        &mut self,
        ui: &mut egui::Ui,
        item_id: i32,
        raw_name: Option<&str>,
        enchant_ids: &[i32],
    ) -> egui::Response {
        const TILE_SIZE: f32 = 38.0;
        self.render_item_tile_sized(ui, item_id, raw_name, enchant_ids, TILE_SIZE)
    }

    /// Same as `render_item_tile` but with a custom tile size (e.g. for compact layouts).
    pub fn render_item_tile_sized(
        &mut self,
        ui: &mut egui::Ui,
        item_id: i32,
        raw_name: Option<&str>,
        enchant_ids: &[i32],
        size: f32,
    ) -> egui::Response {
        let display_name = self.tile_display_name(item_id, raw_name);
        let (item_name, stack_count) = Self::extract_stack_from_name(&display_name);
        let is_shiny = self.is_shiny(item_id);

        self.render_item_slot(
            ui,
            item_id,
            &item_name,
            enchant_ids,
            is_shiny,
            size,
            stack_count,
        )
    }

    /// [`Self::render_item_tile_sized`] without the detailed hover tooltip, for
    /// callers that show their own. Returns the tile's response and item name.
    pub fn render_item_tile_plain(
        &mut self,
        ui: &mut egui::Ui,
        item_id: i32,
        raw_name: Option<&str>,
        enchant_ids: &[i32],
        size: f32,
    ) -> (egui::Response, String) {
        let display_name = self.tile_display_name(item_id, raw_name);
        let (item_name, stack_count) = Self::extract_stack_from_name(&display_name);
        let is_shiny = self.is_shiny(item_id);
        let slot_id = ui.next_auto_id();
        let response = ui
            .push_id(slot_id, |ui| {
                self.render_item_slot_inner_no_tooltip(
                    ui,
                    item_id,
                    &item_name,
                    enchant_ids,
                    is_shiny,
                    size,
                    stack_count,
                    egui::Sense::hover(),
                )
            })
            .inner;
        (response, item_name)
    }

    /// `raw_name` unless it is missing or unresolved, else the asset name.
    fn tile_display_name(&self, item_id: i32, raw_name: Option<&str>) -> String {
        match raw_name {
            // Re-resolve if name is unknown or is an unresolved localization key like {textiles.X}
            Some(name)
                if !name.starts_with("Unknown (")
                    && !(name.starts_with('{') && name.ends_with('}')) =>
            {
                name.to_string()
            }
            _ => self.item_name(item_id).unwrap_or_else(|| {
                raw_name
                    .map(|n| n.to_string())
                    .unwrap_or_else(|| format!("Item 0x{:04X}", item_id))
            }),
        }
    }

    /// Flexible item tile renderer: `highlight` paints the bright-yellow search
    /// background, `clickable` makes the tile respond to clicks (click-to-filter).
    pub fn render_item_tile_ex(
        &mut self,
        ui: &mut egui::Ui,
        item_id: i32,
        raw_name: Option<&str>,
        enchant_ids: &[i32],
        highlight: bool,
        clickable: bool,
    ) -> egui::Response {
        let sense = if clickable {
            egui::Sense::click()
        } else {
            egui::Sense::hover()
        };
        self.render_item_tile_lazy(ui, item_id, raw_name, enchant_ids, 38.0, sense, highlight)
    }
    /// Same as `render_item_tile` but responds to clicks.
    pub fn render_item_tile_clickable(
        &mut self,
        ui: &mut egui::Ui,
        item_id: i32,
        raw_name: Option<&str>,
        enchant_ids: &[i32],
    ) -> egui::Response {
        self.render_item_tile_clickable_sized(ui, item_id, raw_name, enchant_ids, 38.0)
    }

    /// Render a clickable item tile at a custom size.
    pub fn render_item_tile_clickable_sized(
        &mut self,
        ui: &mut egui::Ui,
        item_id: i32,
        raw_name: Option<&str>,
        enchant_ids: &[i32],
        size: f32,
    ) -> egui::Response {
        self.render_item_tile_lazy(
            ui,
            item_id,
            raw_name,
            enchant_ids,
            size,
            egui::Sense::click(),
            false,
        )
    }

    /// Allocate the slot rect first and skip all AssetManager / String work when
    /// the slot is outside the current clip rect.
    fn render_item_tile_lazy(
        &mut self,
        ui: &mut egui::Ui,
        item_id: i32,
        raw_name: Option<&str>,
        enchant_ids: &[i32],
        size: f32,
        sense: egui::Sense,
        highlight: bool,
    ) -> egui::Response {
        let (rect, response) = ui.allocate_exact_size(egui::vec2(size, size), sense);
        if !ui.is_rect_visible(rect) {
            return response;
        }
        let display_name = match raw_name {
            Some(name)
                if !name.starts_with("Unknown (")
                    && !(name.starts_with('{') && name.ends_with('}')) =>
            {
                name.to_string()
            }
            _ => self.item_name(item_id).unwrap_or_else(|| {
                raw_name
                    .map(|n| n.to_string())
                    .unwrap_or_else(|| format!("Item 0x{:04X}", item_id))
            }),
        };
        let (item_name, stack_count) = Self::extract_stack_from_name(&display_name);
        let is_shiny = self.is_shiny(item_id);
        self.paint_item_slot_at(
            ui,
            rect,
            response,
            item_id,
            &item_name,
            enchant_ids,
            is_shiny,
            size,
            stack_count,
            sense,
            true,
            highlight,
        )
    }

    pub fn render_item_slot(
        &mut self,
        ui: &mut egui::Ui,
        item_id: i32,
        item_name: &str,
        enchant_ids: &[i32],
        is_shiny: bool,
        size: f32,
        stack_count: u8,
    ) -> egui::Response {
        self.render_item_slot_with_sense(
            ui,
            item_id,
            item_name,
            enchant_ids,
            is_shiny,
            size,
            stack_count,
            egui::Sense::hover(),
            false,
        )
    }

    /// Flexible item slot renderer: `highlight` paints the bright-yellow search
    /// background, `clickable` makes the slot respond to clicks (for click-to-filter).
    pub fn render_item_slot_ex(
        &mut self,
        ui: &mut egui::Ui,
        item_id: i32,
        item_name: &str,
        enchant_ids: &[i32],
        is_shiny: bool,
        size: f32,
        stack_count: u8,
        highlight: bool,
        clickable: bool,
    ) -> egui::Response {
        let sense = if clickable {
            egui::Sense::click()
        } else {
            egui::Sense::hover()
        };
        self.render_item_slot_with_sense(
            ui,
            item_id,
            item_name,
            enchant_ids,
            is_shiny,
            size,
            stack_count,
            sense,
            highlight,
        )
    }

    fn render_item_slot_with_sense(
        &mut self,
        ui: &mut egui::Ui,
        item_id: i32,
        item_name: &str,
        enchant_ids: &[i32],
        is_shiny: bool,
        size: f32,
        stack_count: u8,
        sense: egui::Sense,
        highlight: bool,
    ) -> egui::Response {
        // Use auto-incrementing ID to ensure each slot is unique within its parent scope
        let slot_id = ui.next_auto_id();
        ui.push_id(slot_id, |ui| {
            self.render_item_slot_inner(
                ui,
                item_id,
                item_name,
                enchant_ids,
                is_shiny,
                size,
                stack_count,
                sense,
                highlight,
            )
        })
        .inner
    }

    fn render_item_slot_inner(
        &mut self,
        ui: &mut egui::Ui,
        item_id: i32,
        item_name: &str,
        enchant_ids: &[i32],
        is_shiny: bool,
        size: f32,
        stack_count: u8,
        sense: egui::Sense,
        highlight: bool,
    ) -> egui::Response {
        self.render_item_slot_inner_impl(
            ui,
            item_id,
            item_name,
            enchant_ids,
            is_shiny,
            size,
            stack_count,
            sense,
            true,
            highlight,
        )
    }

    fn render_item_slot_inner_no_tooltip(
        &mut self,
        ui: &mut egui::Ui,
        item_id: i32,
        item_name: &str,
        enchant_ids: &[i32],
        is_shiny: bool,
        size: f32,
        stack_count: u8,
        sense: egui::Sense,
    ) -> egui::Response {
        self.render_item_slot_inner_impl(
            ui,
            item_id,
            item_name,
            enchant_ids,
            is_shiny,
            size,
            stack_count,
            sense,
            false,
            false,
        )
    }

    fn render_item_slot_inner_impl(
        &mut self,
        ui: &mut egui::Ui,
        item_id: i32,
        item_name: &str,
        enchant_ids: &[i32],
        is_shiny: bool,
        size: f32,
        stack_count: u8,
        sense: egui::Sense,
        show_tooltip: bool,
        highlight: bool,
    ) -> egui::Response {
        // Allocate space for the item
        let (rect, response) = ui.allocate_exact_size(egui::vec2(size, size), sense);
        self.paint_item_slot_at(
            ui,
            rect,
            response,
            item_id,
            item_name,
            enchant_ids,
            is_shiny,
            size,
            stack_count,
            sense,
            show_tooltip,
            highlight,
        )
    }

    fn paint_item_slot_at(
        &mut self,
        ui: &mut egui::Ui,
        rect: Rect,
        response: egui::Response,
        item_id: i32,
        item_name: &str,
        enchant_ids: &[i32],
        is_shiny: bool,
        size: f32,
        stack_count: u8,
        sense: egui::Sense,
        show_tooltip: bool,
        highlight: bool,
    ) -> egui::Response {
        let enchant_count = enchant_ids.len();

        if ui.is_rect_visible(rect) {
            let ui_visuals = ui.visuals();
            let painter = ui.painter();
            let ctx = ui.ctx().clone();

            // Draw background: bright yellow when highlighted (search match),
            // dark otherwise.
            if highlight {
                painter.rect_filled(rect, 4.0, Color32::from_rgb(255, 214, 0));
                painter.rect_stroke(
                    rect,
                    4.0,
                    egui::Stroke::new(1.5_f32, Color32::from_rgb(255, 176, 0)),
                    egui::StrokeKind::Outside,
                );
            } else {
                painter.rect_filled(rect, 4.0, crate::ui_colors::slot_fill(ui_visuals));
                painter.rect_stroke(
                    rect,
                    4.0,
                    egui::Stroke::new(1.0_f32, crate::ui_colors::slot_stroke(ui_visuals)),
                    egui::StrokeKind::Outside,
                );
            }

            // Draw sprite with glow effect for enchanted items
            let inner_rect = rect.shrink(3.0);

            // Pre-generate dyed texture for dye/cloth items (if applicable)
            self.ensure_dye_cache(&ctx, item_id);

            // For enchanted items, draw the pre-generated glow texture (includes glow + outline + sprite)
            let sprite_drawn = if enchant_count > 0 {
                let glow_color = Self::enchant_glow_color(enchant_count);
                let glow_size = 7u8;
                self.draw_glowed_sprite(&ctx, ui, item_id, inner_rect, glow_color, glow_size)
            } else {
                // No enchants - draw sprite with contour outline at native
                // frame scale so padded art (potions, blueprints) renders at a
                // consistent proportion instead of filling the cell.
                self.draw_outlined_sprite_in_rect_native(ui, item_id, inner_rect)
            };

            // Fallback: draw item ID if sprite couldn't be drawn
            if !sprite_drawn {
                painter.text(
                    rect.center(),
                    egui::Align2::CENTER_CENTER,
                    format!("{:X}", item_id),
                    egui::FontId::proportional(if size > 30.0 {
                        10.0
                    } else if size > 24.0 {
                        8.0
                    } else {
                        6.0
                    }),
                    Color32::WHITE,
                );
            }

            // Draw shiny overlay in top-left corner (1/4 of slot size, pixel-perfect)
            if is_shiny {
                if let Some((tex_id, slot)) = self.ensure_shiny_slot(ui.ctx()) {
                    // Pixel-perfect scaling: shiny sprite is 50x50, target is 1/4 slot size
                    let dpi_scale = ui.ctx().pixels_per_point();
                    let target_logical = size / 4.0;
                    let target_physical = target_logical * dpi_scale;
                    // Round to nearest whole physical pixel for crisp rendering
                    let scaled_physical = target_physical.round();
                    let overlay_size = scaled_physical / dpi_scale;

                    let shiny_rect =
                        Rect::from_min_size(rect.left_top(), Vec2::new(overlay_size, overlay_size));
                    painter.image(tex_id, shiny_rect, slot.uv, Color32::WHITE);
                }
            }

            // Blueprint: stamp the unlocked item's icon in the top-left corner.
            self.draw_blueprint_unlock_overlay(ui, item_id, rect);

            // Draw enchant overlay in bottom-right corner (pixel-perfect integer scaling)
            if enchant_count > 0 {
                // Select texture based on enchant count: 1=Uncommon, 2=Rare, 3=Legendary, 4+=Divine
                let tex_idx = (enchant_count.min(4) - 1) as usize;
                if let Some((tex_id, slot)) = self.ensure_enchant_slot(ui.ctx(), tex_idx) {
                    // Pixel-perfect scaling: enchant sprites are 16x16.
                    // To avoid uneven pixel mapping, the physical size must be
                    // an exact integer multiple of 16 (1x=16px, 2x=32px, etc.).
                    let sprite_native = 16.0_f32;
                    let dpi_scale = ui.ctx().pixels_per_point();
                    let target_logical = size / 3.0; // ~1/3 of slot
                    let target_physical = target_logical * dpi_scale;
                    let physical_scale = (target_physical / sprite_native).round().max(1.0);
                    let overlay_size = (sprite_native * physical_scale) / dpi_scale;

                    let enchant_rect = Rect::from_min_size(
                        Pos2::new(rect.right() - overlay_size, rect.bottom() - overlay_size),
                        Vec2::new(overlay_size, overlay_size),
                    );
                    painter.image(tex_id, enchant_rect, slot.uv, Color32::WHITE);
                }
            }

            // Draw stack count in bottom-right corner (only if stack > 1)
            if stack_count > 1 {
                let scale = size / 28.0; // 28.0 is our "standard" size
                let count_text = format!("{}", stack_count);
                let font = egui::FontId::proportional(11.0 * scale.min(1.2));
                let text_pos = egui::pos2(rect.right() - 3.0, rect.bottom() - 3.0);

                // Draw text shadow/outline for readability
                for dx in [-1.0, 0.0, 1.0] {
                    for dy in [-1.0, 0.0, 1.0] {
                        if dx != 0.0 || dy != 0.0 {
                            painter.text(
                                egui::pos2(text_pos.x + dx, text_pos.y + dy),
                                egui::Align2::RIGHT_BOTTOM,
                                &count_text,
                                font.clone(),
                                Color32::BLACK,
                            );
                        }
                    }
                }
                // Draw the actual count
                painter.text(
                    text_pos,
                    egui::Align2::RIGHT_BOTTOM,
                    &count_text,
                    font,
                    Color32::WHITE,
                );
            }

            // Draw hover highlight for clickable items
            if sense.senses_click() && response.hovered() {
                painter.rect_stroke(
                    rect,
                    4.0,
                    egui::Stroke::new(2.0_f32, Color32::from_rgb(100, 150, 200)),
                    egui::StrokeKind::Outside,
                );
                ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
            }
        }

        // Tooltip - keep alive while pointer is over slot or popup itself
        if show_tooltip && (response.contains_pointer() || response.is_tooltip_open()) {
            // Append "(Click to filter)" hint for clickable items
            let tooltip_item_name = if sense.senses_click() {
                format!("{}\n(Click to filter)", item_name)
            } else {
                item_name.to_string()
            };
            self.render_item_tooltip(
                ui,
                rect,
                response.clone(),
                item_id,
                &tooltip_item_name,
                enchant_ids,
                is_shiny,
                stack_count,
                true,
                &[],
                "",
            );
        }

        response
    }

    /// Paint a batch of already-allocated item slots in texture-grouped passes
    /// (backgrounds -> glow atlas -> outlined atlas -> shiny -> blueprints ->
    /// enchant gems by tier -> text/borders/dim -> hovered tooltip) to minimize
    /// GPU texture switches while preserving identical visuals.
    pub fn paint_batched_slots(&mut self, ui: &egui::Ui, slots: &[BatchedSlot]) {
        if slots.is_empty() {
            return;
        }
        let ui_visuals = ui.visuals();
        let painter = ui.painter();
        let ctx = ui.ctx().clone();
        let dpi_scale = ctx.pixels_per_point();
        let normal_fill = crate::ui_colors::slot_fill(ui_visuals);
        let normal_stroke = egui::Stroke::new(1.0_f32, crate::ui_colors::slot_stroke(ui_visuals));
        let highlight_fill = Color32::from_rgb(255, 214, 0);
        let highlight_stroke = egui::Stroke::new(1.5_f32, Color32::from_rgb(255, 176, 0));

        // Pass 1: Slot backgrounds & borders.
        for s in slots {
            if s.highlight {
                painter.rect_filled(s.rect, 4.0, highlight_fill);
                painter.rect_stroke(s.rect, 4.0, highlight_stroke, egui::StrokeKind::Outside);
            } else {
                painter.rect_filled(s.rect, 4.0, normal_fill);
                painter.rect_stroke(s.rect, 4.0, normal_stroke, egui::StrokeKind::Outside);
            }
        }

        // Pass 2: Enchant glow halos (shared `glow_atlas`).
        for s in slots {
            if s.enchant_count == 0 {
                continue;
            }
            self.ensure_dye_cache(&ctx, s.item_id);
            let inner_rect = s.rect.shrink(3.0);
            let Some(sprite_data) = get_asset_manager().get_object_sprite(s.item_id) else {
                continue;
            };
            let sprite_w = sprite_data.width as f32;
            let sprite_h = sprite_data.height as f32;
            let raw_scale = (inner_rect.width() * dpi_scale / sprite_w)
                .min(inner_rect.height() * dpi_scale / sprite_h);
            let physical_scale = if raw_scale >= 1.0 {
                raw_scale.floor()
            } else {
                raw_scale
            };
            let scaled_w = (sprite_w * physical_scale) / dpi_scale;
            let scaled_h = (sprite_h * physical_scale) / dpi_scale;
            let content_off = self.content_offset_display(s.item_id, ui, physical_scale as u32);
            let sprite_rect = Rect::from_center_size(
                inner_rect.center() + content_off,
                egui::vec2(scaled_w, scaled_h),
            );
            let glow_color = Self::enchant_glow_color(s.enchant_count);
            let glow_size = 7u8;
            let target_size = (sprite_w * physical_scale) as u32;
            let key: GlowCacheKey = (
                s.item_id,
                ((glow_color.r() as u32) << 16)
                    | ((glow_color.g() as u32) << 8)
                    | (glow_color.b() as u32),
                glow_size,
                target_size,
            );
            if !self.glow_cache.contains_key(&key) {
                if let Some(color_image) =
                    self.generate_glow_image(s.item_id, glow_color, glow_size, target_size)
                {
                    let slot = self.glow_atlas.insert(&ctx, color_image);
                    self.glow_cache.insert(key, slot);
                } else {
                    self.touch_or_request_atlas(&ctx, sprite_data.atlas_id);
                }
            }
            if let Some(&slot) = self.glow_cache.get(&key) {
                painter.image(
                    self.glow_atlas.texture_id(slot),
                    sprite_rect.expand(glow_size as f32),
                    slot.uv,
                    Color32::WHITE,
                );
            }
        }

        // Pass 3: Baked outlined sprites (shared `outlined_atlas`).
        let mut drawn = vec![false; slots.len()];
        for (idx, s) in slots.iter().enumerate() {
            let inner_rect = s.rect.shrink(3.0);
            self.ensure_dye_cache(&ctx, s.item_id);
            drawn[idx] = self.draw_outlined_sprite_in_rect_native(ui, s.item_id, inner_rect);
        }

        // Pass 4: Shiny overlays (packed into `raw_atlas`).
        if slots.iter().any(|s| self.is_shiny(s.item_id)) {
            if let Some((tex_id, slot)) = self.ensure_shiny_slot(&ctx) {
                for s in slots {
                    if self.is_shiny(s.item_id) {
                        let overlay_size = ((s.size / 4.0) * dpi_scale).round() / dpi_scale;
                        let shiny_rect = Rect::from_min_size(
                            s.rect.left_top(),
                            Vec2::new(overlay_size, overlay_size),
                        );
                        painter.image(tex_id, shiny_rect, slot.uv, Color32::WHITE);
                    }
                }
            }
        }

        // Pass 5: Blueprint overlays (shared `raw_atlas`).
        for s in slots {
            self.draw_blueprint_unlock_overlay(ui, s.item_id, s.rect);
        }

        // Pass 6: Enchant corner gems (packed into `raw_atlas`, sharing the same
        // TextureId as Pass 4 & Pass 5).
        for tier_idx in 0..4usize {
            if !slots
                .iter()
                .any(|s| s.enchant_count > 0 && (s.enchant_count.min(4) - 1) == tier_idx)
            {
                continue;
            }
            let Some((tex_id, slot)) = self.ensure_enchant_slot(&ctx, tier_idx) else {
                continue;
            };
            for s in slots {
                if s.enchant_count == 0 || (s.enchant_count.min(4) - 1) != tier_idx {
                    continue;
                }
                let physical_scale = ((s.size / 3.0) * dpi_scale / 16.0).round().max(1.0);
                let overlay_size = (16.0 * physical_scale) / dpi_scale;
                let enchant_rect = Rect::from_min_size(
                    Pos2::new(
                        s.rect.right() - overlay_size,
                        s.rect.bottom() - overlay_size,
                    ),
                    Vec2::new(overlay_size, overlay_size),
                );
                painter.image(tex_id, enchant_rect, slot.uv, Color32::WHITE);
            }
        }

        // Pass 7: Text (fallback IDs, stack counts, totals xN), dim overlays, active/hover borders.
        let mut tooltip_idx: Option<usize> = None;
        for (idx, s) in slots.iter().enumerate() {
            if !drawn[idx] {
                painter.text(
                    s.rect.center(),
                    egui::Align2::CENTER_CENTER,
                    format!("{:X}", s.item_id),
                    egui::FontId::proportional(if s.size > 30.0 {
                        10.0
                    } else if s.size > 24.0 {
                        8.0
                    } else {
                        6.0
                    }),
                    Color32::WHITE,
                );
            }

            // Stackable suffix count (consistent with `render_item_slot_inner_impl` / Pass 8).
            let (_, stack_num) = get_asset_manager().get_stack_info(s.item_id);
            if stack_num > 1 {
                let scale = s.size / 28.0;
                let count_text = format!("{}", stack_num);
                let font = egui::FontId::proportional(11.0 * scale.min(1.2));
                let text_pos = egui::pos2(s.rect.right() - 3.0, s.rect.bottom() - 3.0);
                let galley = painter.layout_no_wrap(count_text, font, Color32::PLACEHOLDER);
                let base_pos =
                    egui::pos2(text_pos.x - galley.size().x, text_pos.y - galley.size().y);
                for dx in -1i32..=1 {
                    for dy in -1i32..=1 {
                        if dx != 0 || dy != 0 {
                            painter.galley(
                                egui::pos2(base_pos.x + dx as f32, base_pos.y + dy as f32),
                                galley.clone(),
                                Color32::BLACK,
                            );
                        }
                    }
                }
                painter.galley(base_pos, galley, Color32::WHITE);
            }

            if s.dim {
                painter.rect_filled(s.rect, 4.0, crate::ui_colors::DIM_OVERLAY);
            }

            if s.response.contains_pointer() || s.response.is_tooltip_open() {
                tooltip_idx = Some(idx);
            }

            if s.response.hovered() && s.clickable {
                painter.rect_stroke(
                    s.rect,
                    4.0,
                    egui::Stroke::new(2.0_f32, Color32::from_rgb(100, 150, 200)),
                    egui::StrokeKind::Outside,
                );
                ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
            }

            // Draw totals active border and xN count on top of hover border
            // (matches original `render_totals_cell` paint order).
            if let Some((count, is_active)) = s.totals_count {
                if is_active {
                    painter.rect_stroke(
                        s.rect,
                        2.0,
                        egui::Stroke::new(2.0_f32, Color32::from_rgb(120, 140, 255)),
                        egui::StrokeKind::Outside,
                    );
                }
                let count_text = format!("x{}", count);
                let font = egui::FontId::proportional(12.0);
                let text_pos = egui::pos2(s.rect.right() - 1.0, s.rect.bottom() - 1.0);
                let text_color = if is_active {
                    Color32::from_rgb(120, 140, 255)
                } else {
                    Color32::WHITE
                };
                let galley = painter.layout_no_wrap(count_text, font, Color32::PLACEHOLDER);
                let base_pos =
                    egui::pos2(text_pos.x - galley.size().x, text_pos.y - galley.size().y);
                for &(dx, dy) in &[
                    (1.0_f32, 0.0_f32),
                    (-1.0, 0.0),
                    (0.0, 1.0),
                    (0.0, -1.0),
                    (1.0, 1.0),
                    (-1.0, -1.0),
                    (1.0, -1.0),
                    (-1.0, 1.0),
                ] {
                    painter.galley(
                        egui::pos2(base_pos.x + dx, base_pos.y + dy),
                        galley.clone(),
                        Color32::BLACK,
                    );
                }
                painter.galley(base_pos, galley, text_color);
            }
        }

        // Pass 8: Tooltip only for the active hovered/open slot (if any).
        if let Some(idx) = tooltip_idx {
            let s = &slots[idx];
            let display_name = self
                .item_name(s.item_id)
                .unwrap_or_else(|| format!("Item 0x{:04X}", s.item_id));
            let (item_name, stack_count) = Self::extract_stack_from_name(&display_name);
            let is_shiny = self.is_shiny(s.item_id);
            let tooltip_name = if s.clickable {
                format!("{}\n(Click to filter)", item_name)
            } else {
                item_name
            };
            self.render_item_tooltip(
                ui,
                s.rect,
                s.response.clone(),
                s.item_id,
                &tooltip_name,
                &s.enchant_buf[..s.enchant_count],
                is_shiny,
                stack_count,
                true,
                &[],
                "",
            );
        }
    }

    /// Render an item sprite at `size` px with the enchant rarity gem overlaid,
    /// plus the full hover tooltip (item name + enchant names + stats), but with
    /// NO slot background frame and no inner padding -- the sprite fills the rect.
    /// Used by Combat History gear columns, which want bare icons like the old
    /// `draw_sprite_in_rect` look but with gems and hover info.
    ///
    /// Scales the sprite by its native frame size, so padded item art (e.g.
    /// Necromancer skulls with transparent padding) renders proportionally
    /// instead of overflowing its cell. Used by the boss-fight detail gear column.
    pub fn render_item_sprite_with_enchants_native(
        &mut self,
        ui: &mut egui::Ui,
        item_id: i32,
        enchant_ids: &[i32],
        size: f32,
    ) -> egui::Response {
        self.render_item_sprite_with_enchants_ex(ui, item_id, enchant_ids, size, true)
    }

    fn render_item_sprite_with_enchants_ex(
        &mut self,
        ui: &mut egui::Ui,
        item_id: i32,
        enchant_ids: &[i32],
        size: f32,
        native_scale: bool,
    ) -> egui::Response {
        let display_name = self
            .item_name(item_id)
            .unwrap_or_else(|| format!("Item 0x{:04X}", item_id));
        let (item_name, _stack) = Self::extract_stack_from_name(&display_name);
        let is_shiny = self.is_shiny(item_id);
        let enchant_count = enchant_ids.len();

        let slot_id = ui.next_auto_id();
        ui.push_id(slot_id, |ui| {
            let (rect, response) =
                ui.allocate_exact_size(egui::vec2(size, size), egui::Sense::hover());

            if ui.is_rect_visible(rect) {
                let sprite_drawn = if enchant_count > 0 {
                    let glow_color = Self::enchant_glow_color(enchant_count);
                    let ctx = ui.ctx().clone();
                    self.draw_glowed_sprite(&ctx, ui, item_id, rect, glow_color, 7)
                } else if native_scale {
                    self.draw_outlined_sprite_in_rect_native(ui, item_id, rect)
                } else {
                    self.draw_outlined_sprite_in_rect(ui, item_id, rect)
                };
                if !sprite_drawn {
                    ui.painter().text(
                        rect.center(),
                        egui::Align2::CENTER_CENTER,
                        format!("{:X}", item_id),
                        egui::FontId::proportional(6.0),
                        Color32::WHITE,
                    );
                }
                if enchant_count > 0 {
                    let gem_size = size * 0.45;
                    let gem_rect = Rect::from_min_size(
                        Pos2::new(rect.right() - gem_size, rect.bottom() - gem_size),
                        Vec2::splat(gem_size),
                    );
                    let tier_idx = (enchant_count.min(4) - 1) as usize;
                    self.draw_enchant_tier_in_rect_scaled(ui, tier_idx, gem_rect);
                }
                self.draw_blueprint_unlock_overlay(ui, item_id, rect);
            }

            self.render_item_tooltip(
                ui,
                rect,
                response.clone(),
                item_id,
                &item_name,
                enchant_ids,
                is_shiny,
                1,
                true,
                &[],
                "",
            );
            response
        })
        .inner
    }

    /// Render an empty item slot (dark background only).
    pub fn render_empty_slot(&self, ui: &mut egui::Ui, size: f32) -> egui::Response {
        // Use auto-incrementing ID to ensure each slot is unique
        let slot_id = ui.next_auto_id();
        ui.push_id(slot_id, |ui| {
            let (rect, response) =
                ui.allocate_exact_size(egui::vec2(size, size), egui::Sense::hover());

            if ui.is_rect_visible(rect) {
                let ui_visuals = ui.visuals();
                let painter = ui.painter();
                painter.rect_filled(rect, 4.0, crate::ui_colors::slot_fill(ui_visuals));
                painter.rect_stroke(
                    rect,
                    4.0,
                    egui::Stroke::new(1.0_f32, crate::ui_colors::slot_stroke(ui_visuals)),
                    egui::StrokeKind::Outside,
                );
            }

            response
        })
        .inner
    }

    /// Render an unavailable/locked item slot (darker background, dashed border).
    /// Used for expansion slots (backpack, extender) when the character doesn't have them.
    pub fn render_unavailable_slot(&self, ui: &mut egui::Ui, size: f32) -> egui::Response {
        let slot_id = ui.next_auto_id();
        ui.push_id(slot_id, |ui| {
            let (rect, response) =
                ui.allocate_exact_size(egui::vec2(size, size), egui::Sense::hover());

            if ui.is_rect_visible(rect) {
                let ui_visuals = ui.visuals();
                let painter = ui.painter();
                // Darker background to indicate unavailable
                painter.rect_filled(
                    rect,
                    4.0,
                    crate::ui_colors::unavailable_slot_fill(ui_visuals),
                );
                // Dashed border effect using corner marks
                let stroke = egui::Stroke::new(
                    1.0_f32,
                    crate::ui_colors::unavailable_slot_stroke(ui_visuals),
                );
                let dash_len = 4.0;
                let corners = [
                    (
                        rect.left_top(),
                        egui::vec2(dash_len, 0.0),
                        egui::vec2(0.0, dash_len),
                    ),
                    (
                        rect.right_top(),
                        egui::vec2(-dash_len, 0.0),
                        egui::vec2(0.0, dash_len),
                    ),
                    (
                        rect.left_bottom(),
                        egui::vec2(dash_len, 0.0),
                        egui::vec2(0.0, -dash_len),
                    ),
                    (
                        rect.right_bottom(),
                        egui::vec2(-dash_len, 0.0),
                        egui::vec2(0.0, -dash_len),
                    ),
                ];
                for (corner, h_offset, v_offset) in corners {
                    painter.line_segment([corner, corner + h_offset], stroke);
                    painter.line_segment([corner, corner + v_offset], stroke);
                }
            }

            response
        })
        .inner
    }

    /// A momentary-turned-toggle button for the Shiny filter, sized/styled like a
    /// compact shadcn toggle but showing the in-game shiny sparkles sprite in place
    /// of a text glyph. Falls back to plain "Shiny" text if the overlay is missing.
    pub fn shiny_toggle(
        &mut self,
        ui: &mut egui::Ui,
        shadcn: &crate::shadcn_ui::Shadcn,
        on: &mut bool,
        tooltip: &str,
    ) -> egui::Response {
        self.load_overlay_sprites(ui.ctx());
        let palette = shadcn.colors();
        let (fill, stroke, text_color) = if *on {
            (
                palette.accent,
                egui::Stroke::new(1.0_f32, palette.accent),
                palette.accent_foreground,
            )
        } else {
            (
                palette.secondary,
                egui::Stroke::new(1.0_f32, palette.border),
                palette.secondary_foreground,
            )
        };
        let label = egui::RichText::new("Shiny").small().color(text_color);
        let shiny = self.ensure_shiny_slot(ui.ctx());
        let resp = ui
            .scope(|ui| {
                ui.spacing_mut().button_padding = egui::vec2(6.0, 2.0);
                let btn = if let Some((tex_id, slot)) = shiny {
                    let img = egui::Image::new(egui::load::SizedTexture::new(
                        tex_id,
                        egui::vec2(14.0, 14.0),
                    ))
                    .uv(slot.uv);
                    egui::Button::image_and_text(img, label)
                } else {
                    egui::Button::new(label)
                };
                ui.add(btn.fill(fill).stroke(stroke).corner_radius(4.0))
            })
            .inner
            .hover_tip(tooltip);
        if resp.clicked() {
            *on = !*on;
        }
        resp
    }

    /// `rarities` is a list of (enchant slot-count, rarity name, whether that rarity has
    /// been discovered) tuples, in display order. An item may show as discovered even if
    /// no longer present on the account (e.g. lost on a dead character, traded, or fed).
    pub fn show_item_tooltip_with_rarities(
        &mut self,
        ui: &egui::Ui,
        response: &egui::Response,
        item_id: i32,
        item_name: &str,
        rarities: &[(u8, &str, bool)],
    ) {
        if !response.wants_hover_tip() {
            return;
        }
        let is_shiny = self.is_shiny(item_id);
        let rect = response.rect;
        let rarities: Vec<(u8, &str, bool, Option<u32>)> = rarities
            .iter()
            .map(|&(slots, name, discovered)| (slots, name, discovered, None))
            .collect();
        self.render_item_tooltip(
            ui,
            rect,
            response.clone(),
            item_id,
            item_name,
            &[],
            is_shiny,
            1,
            true,
            &rarities,
            "Rarities discovered",
        );
    }

    /// Render an item tile (sprite + tooltip) with a "Rarities tracked" section appended,
    /// showing the tracked drop count per enchant slot-count. Used by the Trophy Hall
    /// tracked-loot section so the rarity breakdown lives in the same tooltip as the
    /// rest of the item info, instead of a separate overlapping popup.
    pub fn render_item_tile_with_rarity_counts(
        &mut self,
        ui: &mut egui::Ui,
        item_id: i32,
        raw_name: Option<&str>,
        rarity_counts: &[(u8, &str, u32)],
    ) -> egui::Response {
        const TILE_SIZE: f32 = 38.0;

        let display_name = match raw_name {
            Some(name)
                if !name.starts_with("Unknown (")
                    && !(name.starts_with('{') && name.ends_with('}')) =>
            {
                name.to_string()
            }
            _ => self.item_name(item_id).unwrap_or_else(|| {
                raw_name
                    .map(|n| n.to_string())
                    .unwrap_or_else(|| format!("Item 0x{:04X}", item_id))
            }),
        };
        let (item_name, stack_count) = Self::extract_stack_from_name(&display_name);
        let is_shiny = self.is_shiny(item_id);

        let slot_id = ui.next_auto_id();
        let response = ui
            .push_id(slot_id, |ui| {
                self.render_item_slot_inner_no_tooltip(
                    ui,
                    item_id,
                    &item_name,
                    &[],
                    is_shiny,
                    TILE_SIZE,
                    stack_count,
                    egui::Sense::hover(),
                )
            })
            .inner;

        if response.wants_hover_tip() {
            let rarities: Vec<(u8, &str, bool, Option<u32>)> = rarity_counts
                .iter()
                .map(|&(slots, name, count)| (slots, name, true, Some(count)))
                .collect();
            let rect = response.rect;
            self.render_item_tooltip(
                ui,
                rect,
                response.clone(),
                item_id,
                &item_name,
                &[],
                is_shiny,
                stack_count,
                true,
                &rarities,
                "Rarities tracked",
            );
        }

        response
    }

    /// Render item tooltip with name, shiny indicator, enchantments, item stats, and ID.
    /// When `show_sprite` is true, renders the item tile (with outline) below the name.
    /// `rarities` optionally appends a section titled `rarities_label` (slot-count, name,
    /// discovered/tracked, optional tracked count).
    fn render_item_tooltip(
        &mut self,
        _ui: &egui::Ui,
        rect: egui::Rect,
        response: egui::Response,
        item_id: i32,
        item_name: &str,
        enchant_ids: &[i32],
        is_shiny: bool,
        stack_count: u8,
        show_sprite: bool,
        rarities: &[(u8, &str, bool, Option<u32>)],
        rarities_label: &str,
    ) {
        use eframe::egui::RichText;
        use realmhound_core::assets::get_asset_manager;

        response.clone().hover_tip_ui(|ui| {
            // Set max width explicitly to prevent overly wide tooltips
            ui.set_max_width(200.0);

            // Item name
            ui.label(RichText::new(item_name).strong());

            if show_sprite {
                self.render_item_slot_inner_no_tooltip(
                    ui,
                    item_id,
                    item_name,
                    enchant_ids,
                    is_shiny,
                    38.0,
                    stack_count,
                    egui::Sense::hover(),
                );
            }

            // Blueprint: show the item it unlocks and the forge (dungeon)
            // collection it counts toward, both with inline sprites.
            if let Some(obj) = get_asset_manager().get_object(item_id) {
                if obj.is_blueprint() {
                    let asset_mgr = get_asset_manager();
                    let sprite_size = 14.0;
                    let text_col = Color32::from_rgb(180, 180, 220);
                    let unlocked = asset_mgr.blueprint_unlocked_item(item_id);
                    let dungeon = obj.collection_icon.and_then(|icon| {
                        asset_mgr
                            .dungeon_name_for_collection_icon(icon)
                            .map(|name| (icon, name))
                    });
                    if unlocked.is_some() || dungeon.is_some() {
                        ui.separator();
                    }
                    if let Some((unlocked_id, unlocked_name)) = unlocked {
                        ui.horizontal_wrapped(|ui| {
                            ui.spacing_mut().item_spacing.x = 3.0;
                            ui.label(RichText::new("Unlocks").small().color(text_col));
                            if let Some(s) = asset_mgr.get_object_sprite(unlocked_id) {
                                self.draw_sprite_from_atlas(ui, &s, sprite_size);
                            }
                            ui.label(
                                RichText::new(unlocked_name)
                                    .small()
                                    .strong()
                                    .color(text_col),
                            );
                        });
                    }
                    if let Some((icon, dungeon)) = dungeon {
                        ui.horizontal_wrapped(|ui| {
                            ui.spacing_mut().item_spacing.x = 3.0;
                            ui.label(
                                RichText::new("Counts in the forge as item from")
                                    .small()
                                    .color(text_col),
                            );
                            let (rect, _) = ui.allocate_exact_size(
                                egui::vec2(sprite_size, sprite_size),
                                egui::Sense::hover(),
                            );
                            self.draw_collection_icon(ui, icon, rect);
                            ui.label(
                                RichText::new(format!("{dungeon} collection"))
                                    .small()
                                    .color(text_col),
                            );
                        });
                    }
                }
            }

            if is_shiny {
                ui.label(
                    RichText::new("⭐ Shiny")
                        .small()
                        .color(Color32::from_rgb(255, 215, 0)),
                );
            }

            // Show enchantments with names and sprites
            if !enchant_ids.is_empty() {
                ui.separator();

                for &ench_id in enchant_ids {
                    // Negative sentinels mark unfilled slots: -1 empty, -2 locked.
                    if ench_id < 0 {
                        let (label, color) = if ench_id == -2 {
                            ("Locked", Color32::from_rgb(180, 120, 120))
                        } else {
                            ("<empty>", Color32::from_gray(150))
                        };
                        ui.horizontal(|ui| {
                            ui.label(RichText::new("  •").small());
                            ui.label(RichText::new(label).small().italics().color(color));
                        });
                        continue;
                    }

                    let name = self
                        .enchant_name(ench_id as u16)
                        .unwrap_or_else(|| format!("Unknown (0x{:03X})", ench_id));

                    ui.horizontal(|ui| {
                        // Try to render enchant sprite (16x16 scaled to 14)
                        let sprite_size = 14.0;
                        let sprite_rendered =
                            self.draw_enchant_sprite_in_tooltip(ui, ench_id as u16, sprite_size);

                        if !sprite_rendered {
                            // Fallback: just show bullet
                            ui.label(RichText::new("  •").small());
                        }

                        ui.label(RichText::new(&name).small());
                    });
                }
            }

            // Stack count (only show if > 1)
            if stack_count > 1 {
                ui.label(
                    RichText::new(format!("Stack: {}", stack_count))
                        .small()
                        .weak(),
                );
            }

            // Show item stats (tier, feed power, fame bonus) if available
            if let Some(obj) = get_asset_manager().get_object(item_id) {
                let has_stats = obj.tier.is_some() || obj.feed_power > 0 || obj.fame_bonus > 0;
                if has_stats {
                    ui.separator();

                    // Tier (show "T0" through "T14", or "UT"/"ST" based on labels)
                    if let Some(tier) = obj.tier {
                        ui.label(RichText::new(format!("Tier: T{}", tier)).small());
                    } else if obj.labels.contains("UT") {
                        ui.label(
                            RichText::new("Tier: UT")
                                .small()
                                .color(Color32::from_rgb(138, 43, 226)),
                        ); // Purple for UT
                    } else if obj.labels.contains("ST") {
                        ui.label(
                            RichText::new("Tier: ST")
                                .small()
                                .color(Color32::from_rgb(255, 165, 0)),
                        ); // Orange for ST
                    }

                    // Feed Power
                    if obj.feed_power > 0 {
                        ui.label(
                            RichText::new(format!("Feed Power: {}", obj.feed_power))
                                .small()
                                .color(Color32::from_rgb(165, 214, 167)),
                        ); // Light green
                    }

                    // Fame Bonus
                    if obj.fame_bonus > 0 {
                        ui.label(
                            RichText::new(format!("Fame Bonus: {}%", obj.fame_bonus))
                                .small()
                                .color(Color32::from_rgb(255, 215, 0)),
                        ); // Gold
                    }
                }
            }

            // Dropped by section (from RealmEye data)
            let realmeye = realmhound_core::assets::get_realmeye_drops();
            if realmhound_core::assets::is_legendary_fishing_rod(item_id) {
                // Tinkerer-only reward: show how it is obtained instead of a drop
                // source, with inline sprites for the Fishing Award and crate.
                ui.separator();
                ui.label(RichText::new("Obtained by:").small().strong());
                let asset_mgr = get_asset_manager();
                let sprite_size = 14.0;
                let text_col = Color32::from_rgb(180, 180, 220);
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing.x = 3.0;
                    ui.label(RichText::new("Trade").small().color(text_col));
                    if let Some(s) =
                        asset_mgr.get_object_sprite(realmhound_core::assets::FISHING_AWARD_ITEM_ID)
                    {
                        self.draw_sprite_from_atlas(ui, &s, sprite_size);
                    }
                    ui.label(
                        RichText::new("Fishing Award (drops from")
                            .small()
                            .color(text_col),
                    );
                    if let Some(s) = asset_mgr
                        .get_object_sprite(realmhound_core::assets::MV_FISHING_LOOT_OBJECT_ID)
                    {
                        self.draw_sprite_from_atlas(ui, &s, sprite_size);
                    }
                    ui.label(
                        RichText::new("MV Fishing Loot) at the Tinkerer.")
                            .small()
                            .color(text_col),
                    );
                });
            } else if realmhound_core::assets::is_plagued_nest_beehemoth_quiver(item_id) {
                // No RealmEye data for the Green Beehemoth Quiver; show a custom
                // note pairing the Killer Bee Queen with the Plagued Nest portal
                // to mark the dungeon-specific version.
                ui.separator();
                ui.label(RichText::new("Drops from:").small().strong());
                let asset_mgr = get_asset_manager();
                let sprite_size = 14.0;
                let text_col = Color32::from_rgb(180, 180, 220);
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing.x = 3.0;
                    if let Some(s) = asset_mgr
                        .get_object_sprite(realmhound_core::assets::KILLER_BEE_QUEEN_OBJECT_ID)
                    {
                        self.draw_sprite_from_atlas(ui, &s, sprite_size);
                    }
                    ui.label(RichText::new("Killer Bee Queen (").small().color(text_col));
                    if let Some(s) = asset_mgr
                        .get_object_sprite(realmhound_core::assets::PLAGUED_NEST_PORTAL_OBJECT_ID)
                    {
                        self.draw_sprite_from_atlas(ui, &s, sprite_size);
                    }
                    ui.label(
                        RichText::new("Plagued Nest version)")
                            .small()
                            .color(text_col),
                    );
                });
            } else if realmhound_core::assets::is_forge_crafted(item_id) {
                ui.separator();
                ui.label(RichText::new("Drops from:").small().strong());
                ui.horizontal(|ui| {
                    ui.label(RichText::new("•").small());
                    ui.label(
                        RichText::new("Forge craft")
                            .small()
                            .color(Color32::from_rgb(180, 180, 220)),
                    );
                });
            } else if let Some(source_name) = realmhound_core::assets::source_name_override(item_id)
            {
                ui.separator();
                ui.label(RichText::new("Drops from:").small().strong());
                ui.horizontal(|ui| {
                    let asset_mgr = get_asset_manager();
                    let sprite_size = 14.0;
                    let mut sprite_drawn = false;
                    if let Some(mob_obj_id) = asset_mgr.killer_sprite_id(source_name) {
                        let mob_obj_id = realmhound_core::assets::normalize_train_sprite(
                            mob_obj_id,
                            source_name,
                        );
                        if let Some(sprite_data) = asset_mgr.get_object_sprite(mob_obj_id) {
                            sprite_drawn =
                                self.draw_sprite_from_atlas(ui, &sprite_data, sprite_size);
                        }
                    }
                    if !sprite_drawn {
                        ui.label(RichText::new("•").small());
                    }
                    ui.label(
                        RichText::new(source_name)
                            .small()
                            .color(Color32::from_rgb(180, 180, 220)),
                    );
                });
            } else {
                // Shiny variants added before RealmEye's scrape lists them carry no
                // drop data of their own; fall back to the non-shiny counterpart
                // (which shares the same in-game display name) so the shiny inherits
                // its "Drops from" sources.
                let asset_mgr = get_asset_manager();
                let mut lookup_id = item_id;
                if realmeye.sources_for_item(item_id).is_empty() && asset_mgr.is_shiny(item_id) {
                    if let Some(base) = asset_mgr
                        .ids_sharing_display_name(item_id)
                        .into_iter()
                        .find(|&id| {
                            id != item_id && !asset_mgr.is_shiny(id) && realmeye.has_item(id)
                        })
                    {
                        lookup_id = base;
                    }
                }
                let sources = realmeye.sources_for_item(lookup_id);
                if !sources.is_empty() {
                    ui.separator();
                    ui.label(RichText::new("Drops from:").small().strong());

                    let mut shown: Vec<&str> = Vec::new();
                    for source in sources {
                        if shown.contains(&source.source_name.as_str()) {
                            continue;
                        }
                        // Cap at 8 so the alien UTs can show all their sources
                        // (up to 4 original + 4 Neo bosses); crowded items still
                        // truncate with a "+N more" summary.
                        if shown.len() >= 8 {
                            let remaining = sources
                                .iter()
                                .map(|s| s.source_name.as_str())
                                .collect::<std::collections::HashSet<_>>()
                                .len()
                                - shown.len();
                            if remaining > 0 {
                                ui.label(
                                    RichText::new(format!("  +{} more", remaining))
                                        .small()
                                        .weak(),
                                );
                            }
                            break;
                        }
                        shown.push(&source.source_name);

                        ui.horizontal(|ui| {
                            let sprite_size = 14.0;
                            let mut sprite_drawn = false;

                            if RealmEyeDropData::is_category_source(&source.source_name) {
                                // Category source - show location name
                                ui.label(RichText::new("•").small());
                                ui.label(
                                    RichText::new(format!(
                                        "{} of {}",
                                        &source.source_name, &source.location_name
                                    ))
                                    .small()
                                    .color(Color32::from_rgb(180, 180, 220)),
                                );
                            } else {
                                if let Some(mob_obj_id) =
                                    asset_mgr.killer_sprite_id(&source.source_name)
                                {
                                    let mob_obj_id =
                                        realmhound_core::assets::normalize_train_sprite(
                                            mob_obj_id,
                                            &source.source_name,
                                        );
                                    if let Some(sprite_data) =
                                        asset_mgr.get_object_sprite(mob_obj_id)
                                    {
                                        sprite_drawn = self.draw_sprite_from_atlas(
                                            ui,
                                            &sprite_data,
                                            sprite_size,
                                        );
                                    }
                                }

                                if !sprite_drawn {
                                    ui.label(RichText::new("•").small());
                                }

                                ui.label(
                                    RichText::new(&source.source_name)
                                        .small()
                                        .color(Color32::from_rgb(180, 180, 220)),
                                );
                            }
                        });
                    }
                }
            }

            // Soulful Affection also has a combine recipe (Gem of Tenderness +
            // Gem of Adoration), shown as an extra note alongside its drop source.
            if realmhound_core::assets::is_soulful_affection(item_id) {
                let asset_mgr = get_asset_manager();
                let sprite_size = 14.0;
                let text_col = Color32::from_rgb(180, 180, 220);
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing.x = 3.0;
                    ui.label(
                        RichText::new("Also obtainable by combining the")
                            .small()
                            .color(text_col),
                    );
                    if let Some(s) = asset_mgr
                        .get_object_sprite(realmhound_core::assets::GEM_OF_TENDERNESS_ITEM_ID)
                    {
                        self.draw_sprite_from_atlas(ui, &s, sprite_size);
                    }
                    ui.label(
                        RichText::new("Gem of Tenderness and")
                            .small()
                            .color(text_col),
                    );
                    if let Some(s) = asset_mgr
                        .get_object_sprite(realmhound_core::assets::GEM_OF_ADORATION_ITEM_ID)
                    {
                        self.draw_sprite_from_atlas(ui, &s, sprite_size);
                    }
                    ui.label(RichText::new("Gem of Adoration.").small().color(text_col));
                });
            }

            // Rarities discovered/tracked (Trophy Hall collection & tracked-loot views)
            if !rarities.is_empty() {
                ui.separator();
                ui.label(RichText::new(rarities_label).small().strong());
                for &(slots, name, obtained, count) in rarities {
                    ui.horizontal(|ui| {
                        let (icon_rect, _) =
                            ui.allocate_exact_size(egui::vec2(24.0, 24.0), egui::Sense::hover());
                        if obtained {
                            self.draw_outlined_sprite_in_rect(ui, item_id, icon_rect);
                        } else {
                            self.draw_outlined_sprite_in_rect_tinted(
                                ui,
                                item_id,
                                icon_rect,
                                Color32::from_rgb(30, 30, 30),
                            );
                        }
                        if slots > 0 {
                            let gem_size = 9.0;
                            let gem_rect = Rect::from_min_size(
                                icon_rect.right_bottom() - egui::vec2(gem_size, gem_size),
                                egui::vec2(gem_size, gem_size),
                            );
                            let gem_tint = if obtained {
                                Color32::WHITE
                            } else {
                                Color32::from_rgb(30, 30, 30)
                            };
                            self.draw_enchant_tier_in_rect_tinted(
                                ui,
                                (slots - 1) as usize,
                                gem_rect,
                                gem_tint,
                            );
                        }
                        let color = if obtained {
                            Color32::WHITE
                        } else {
                            Color32::from_gray(90)
                        };
                        let label_text = match count {
                            Some(n) => format!("{} ×{}", name, n),
                            None => name.to_string(),
                        };
                        ui.label(RichText::new(label_text).small().color(color));
                    });
                }
            } else if let Some(counts) = self
                .owned_rarities
                .get(&item_id)
                .copied()
                .filter(|_| !self.hide_owned_rarity)
            {
                // Owned-rarity breakdown for enchantable equipment the account
                // owns (Treasury / Characters / Vault and generic tooltips).
                let is_gear = crate::rendering::rarity::is_enchantable(item_id);
                let possible = crate::rendering::rarity::possible_rarities(item_id);
                let total: u32 = possible.iter().map(|&s| counts[s as usize]).sum();
                if is_gear && !possible.is_empty() && total > 0 {
                    ui.separator();
                    ui.label(RichText::new("Owned rarity").small().strong());
                    for &slots in possible {
                        let n = counts[slots as usize];
                        let obtained = n > 0;
                        let name = crate::rendering::rarity::rarity_name(slots);
                        ui.horizontal(|ui| {
                            let (icon_rect, _) = ui
                                .allocate_exact_size(egui::vec2(24.0, 24.0), egui::Sense::hover());
                            if obtained {
                                self.draw_outlined_sprite_in_rect(ui, item_id, icon_rect);
                            } else {
                                self.draw_outlined_sprite_in_rect_tinted(
                                    ui,
                                    item_id,
                                    icon_rect,
                                    Color32::from_rgb(30, 30, 30),
                                );
                            }
                            if slots > 0 {
                                let gem_size = 9.0;
                                let gem_rect = Rect::from_min_size(
                                    icon_rect.right_bottom() - egui::vec2(gem_size, gem_size),
                                    egui::vec2(gem_size, gem_size),
                                );
                                let gem_tint = if obtained {
                                    Color32::WHITE
                                } else {
                                    Color32::from_rgb(30, 30, 30)
                                };
                                self.draw_enchant_tier_in_rect_tinted(
                                    ui,
                                    (slots - 1) as usize,
                                    gem_rect,
                                    gem_tint,
                                );
                            }
                            let color = if obtained {
                                Color32::WHITE
                            } else {
                                Color32::from_gray(90)
                            };
                            ui.label(
                                RichText::new(format!("{} ×{}", name, n))
                                    .small()
                                    .color(color),
                            );
                        });
                    }
                }
            }

            ui.separator();
            // Item id on the left, the account-owned `OWNED` tag pinned to the
            // bottom-right on the same row.
            let owned = self.owned_tag(item_id);
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new(format!("ID: 0x{:04X}", item_id))
                        .small()
                        .weak(),
                );
                if let Some(also_seasonal) = owned {
                    ui.with_layout(
                        eframe::egui::Layout::right_to_left(eframe::egui::Align::Center),
                        |ui| {
                            crate::ui_ext::status_pill(
                                ui,
                                "OWNED",
                                if also_seasonal {
                                    crate::ui_ext::PILL_GREEN
                                } else {
                                    crate::ui_ext::PILL_GOLD
                                },
                            );
                        },
                    );
                }
            });
        });

        // Suppress the unused variable warning for rect/tooltip_id
        let _ = rect;
    }

    /// Draw an enchantment sprite in a tooltip context.
    /// Returns true if the sprite was rendered successfully.
    fn draw_enchant_sprite_in_tooltip(
        &self,
        ui: &mut egui::Ui,
        enchant_id: u16,
        size: f32,
    ) -> bool {
        let sprite_data = match get_asset_manager().get_enchant_sprite(enchant_id) {
            Some(s) => s,
            None => return false,
        };

        let (tex_id, uv) = match self.ensure_raw_sprite(
            ui.ctx(),
            sprite_data.atlas_id,
            sprite_data.x,
            sprite_data.y,
            sprite_data.width,
            sprite_data.height,
        ) {
            Some(pair) => pair,
            None => return false,
        };

        // Allocate space and draw
        let (rect, _response) = ui.allocate_exact_size(Vec2::new(size, size), egui::Sense::hover());

        if ui.is_rect_visible(rect) {
            ui.painter().image(tex_id, rect, uv, Color32::WHITE);
        }

        true
    }

    /// Draw an enchantment sprite (16x16) centered in `rect`. Public variant of
    /// [`Self::draw_enchant_sprite_in_tooltip`] for settings rows and pickers.
    /// Returns false if the sprite or its atlas is not loaded.
    pub fn draw_enchant_sprite_in_rect(&self, ui: &egui::Ui, enchant_id: u16, rect: Rect) -> bool {
        if !ui.is_rect_visible(rect) {
            return true;
        }
        let sprite_data = match get_asset_manager().get_enchant_sprite(enchant_id) {
            Some(s) => s,
            None => return false,
        };
        let (tex_id, uv) = match self.ensure_raw_sprite(
            ui.ctx(),
            sprite_data.atlas_id,
            sprite_data.x,
            sprite_data.y,
            sprite_data.width,
            sprite_data.height,
        ) {
            Some(pair) => pair,
            None => return false,
        };
        ui.painter().image(tex_id, rect, uv, Color32::WHITE);
        true
    }

    /// Draw any sprite from atlas data at a given size.
    fn draw_sprite_from_atlas(
        &mut self,
        ui: &mut egui::Ui,
        sprite_data: &realmhound_core::assets::SpriteData,
        size: f32,
    ) -> bool {
        // Fast path: if already trimmed & cached in `raw_atlas`, draw without
        // requiring CPU `atlas_images` to be resident (zero flicker after eviction).
        let (tx, ty, tw, th) = if let Some(&cached) = self.trim_cache.get(&(
            sprite_data.atlas_id,
            sprite_data.x,
            sprite_data.y,
            sprite_data.width,
            sprite_data.height,
        )) {
            cached
        } else {
            if !self.touch_or_request_atlas(ui.ctx(), sprite_data.atlas_id) {
                return false;
            }
            let Some(t) = self.trimmed_region(
                sprite_data.atlas_id,
                sprite_data.x,
                sprite_data.y,
                sprite_data.width,
                sprite_data.height,
            ) else {
                return false;
            };
            t
        };

        let (tex_id, uv) =
            match self.ensure_raw_sprite(ui.ctx(), sprite_data.atlas_id, tx, ty, tw, th) {
                Some(pair) => pair,
                None => return false,
            };

        let (w, h) = (tw.max(1) as f32, th.max(1) as f32);
        let fit = size / w.max(h);
        let (rect, _) = ui.allocate_exact_size(Vec2::new(w * fit, h * fit), egui::Sense::hover());

        if ui.is_rect_visible(rect) {
            ui.painter().image(tex_id, rect, uv, Color32::WHITE);
        }

        true
    }

    /// Render a filter pill (icon + label + close button).
    /// Shared widget used by Treasury and Loot panels.
    /// Returns true if the close button was clicked.
    pub fn render_filter_pill(
        &mut self,
        ui: &mut egui::Ui,
        icon_id: i32,
        label: &str,
        bg_color: Color32,
    ) -> bool {
        const H: f32 = 20.0;
        const LEFT_PAD: f32 = 4.0;
        const ICON: f32 = 16.0;
        const GAP1: f32 = 4.0; // icon -> text
        const GAP2: f32 = 6.0; // text -> ×
        const X_W: f32 = 10.0;
        const RIGHT_PAD: f32 = 6.0;

        // A single fixed-width widget (icon + label + ✕), not a nested
        // `Frame`/`horizontal`: the enclosing `horizontal_wrapped` filter bar can
        // only measure a pill's width -- and thus wrap it onto a second row
        // instead of letting it overflow the right edge -- when the pill is one
        // atomic allocation. Clicking anywhere on the pill removes its filter.
        let font = egui::FontId::proportional(11.0);
        let galley = ui
            .painter()
            .layout_no_wrap(label.to_string(), font.clone(), Color32::WHITE);
        let text_w = galley.size().x;
        let width = LEFT_PAD + ICON + GAP1 + text_w + GAP2 + X_W + RIGHT_PAD;

        let (rect, resp) = ui.allocate_exact_size(egui::vec2(width, H), egui::Sense::click());
        let hovered = resp.hovered();
        let clicked = resp.clicked();
        if hovered {
            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        }

        ui.painter()
            .rect_filled(rect, egui::CornerRadius::same(4), bg_color);

        let icon_rect = egui::Rect::from_min_size(
            egui::pos2(rect.left() + LEFT_PAD, rect.center().y - ICON / 2.0),
            egui::vec2(ICON, ICON),
        );
        if icon_id > 0 {
            if !self.draw_outlined_sprite_in_rect_filled(ui, icon_id, icon_rect) {
                self.draw_sprite_in_rect(ui, icon_id, icon_rect);
            }
        } else {
            ui.painter().text(
                icon_rect.center(),
                egui::Align2::CENTER_CENTER,
                "?",
                egui::FontId::proportional(10.0),
                Color32::WHITE,
            );
        }

        let text_pos = egui::pos2(
            icon_rect.right() + GAP1,
            rect.center().y - galley.size().y / 2.0,
        );
        ui.painter().galley(text_pos, galley, Color32::WHITE);

        let x_center = egui::pos2(rect.right() - RIGHT_PAD - X_W / 2.0, rect.center().y);
        let x_color = if hovered {
            Color32::from_rgb(255, 120, 120)
        } else {
            Color32::from_gray(200)
        };
        ui.painter().text(
            x_center,
            egui::Align2::CENTER_CENTER,
            "\u{00d7}",
            font,
            x_color,
        );

        resp.on_hover_text(format!("Remove {label} filter"));
        clicked
    }

    /// Filter pill that renders a dyed, outlined character sprite as its icon
    /// (matching how player rows are drawn in the fight roster). Falls back to a
    /// flat sprite, then a "?" glyph, when dye/sprite data is unavailable.
    pub fn render_filter_pill_character(
        &mut self,
        ui: &mut egui::Ui,
        sprite_id: i32,
        tex1: u32,
        tex2: u32,
        label: &str,
        bg_color: Color32,
    ) -> bool {
        const H: f32 = 20.0;
        const LEFT_PAD: f32 = 4.0;
        const ICON: f32 = 16.0;
        const GAP1: f32 = 4.0;
        const GAP2: f32 = 6.0;
        const X_W: f32 = 10.0;
        const RIGHT_PAD: f32 = 6.0;

        // Single atomic widget (see [`Self::render_filter_pill`]) so a wrapping
        // filter bar can measure and fold it. Clicking removes the filter.
        let font = egui::FontId::proportional(11.0);
        let galley = ui
            .painter()
            .layout_no_wrap(label.to_string(), font.clone(), Color32::WHITE);
        let text_w = galley.size().x;
        let width = LEFT_PAD + ICON + GAP1 + text_w + GAP2 + X_W + RIGHT_PAD;

        let (rect, resp) = ui.allocate_exact_size(egui::vec2(width, H), egui::Sense::click());
        let hovered = resp.hovered();
        let clicked = resp.clicked();
        if hovered {
            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        }

        ui.painter()
            .rect_filled(rect, egui::CornerRadius::same(4), bg_color);

        let icon_rect = egui::Rect::from_min_size(
            egui::pos2(rect.left() + LEFT_PAD, rect.center().y - ICON / 2.0),
            egui::vec2(ICON, ICON),
        );
        let drawn = sprite_id > 0
            && (self.draw_dyed_outlined_character_sprite(ui, sprite_id, icon_rect, 6, tex1, tex2)
                || self.draw_sprite_in_rect(ui, sprite_id, icon_rect));
        if !drawn {
            ui.painter().text(
                icon_rect.center(),
                egui::Align2::CENTER_CENTER,
                "?",
                egui::FontId::proportional(10.0),
                Color32::WHITE,
            );
        }

        let text_pos = egui::pos2(
            icon_rect.right() + GAP1,
            rect.center().y - galley.size().y / 2.0,
        );
        ui.painter().galley(text_pos, galley, Color32::WHITE);

        let x_center = egui::pos2(rect.right() - RIGHT_PAD - X_W / 2.0, rect.center().y);
        let x_color = if hovered {
            Color32::from_rgb(255, 120, 120)
        } else {
            Color32::from_gray(200)
        };
        ui.painter().text(
            x_center,
            egui::Align2::CENTER_CENTER,
            "\u{00d7}",
            font,
            x_color,
        );

        resp.on_hover_text(format!("Remove {label} filter"));
        clicked
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unlocks(wardrobe: &[i32], regular: &[i32], seasonal: &[i32]) -> OwnedUnlocks {
        OwnedUnlocks {
            wardrobe: wardrobe.iter().copied().collect(),
            blueprints_regular: regular.iter().copied().collect(),
            blueprints_seasonal: seasonal.iter().copied().collect(),
        }
    }

    #[test]
    fn owned_tag_marks_wardrobe_items_gold() {
        let owned = unlocks(&[64979, 65040], &[], &[]);
        // A skin or emote the account owns: gold, whatever forge state exists.
        assert_eq!(owned.tag(64979, Unlocks::Nothing), Some(false));
        assert_eq!(owned.tag(65040, Unlocks::Nothing), Some(false));
        // An item the account does not own gets no tag.
        assert_eq!(owned.tag(12345, Unlocks::Nothing), None);
    }

    #[test]
    fn owned_tag_marks_cosmetic_unlockers_by_their_target() {
        // A skin item or pet stone is keyed on the cosmetic object it unlocks,
        // not on its own id.
        const SKIN_ITEM: i32 = 9240;
        const SKIN_OBJECT: i32 = 9226;
        const STONE: i32 = 19141;
        const PET_SKIN: i32 = 19140;
        let owns_skin = unlocks(&[SKIN_OBJECT, PET_SKIN], &[], &[]);
        assert_eq!(
            owns_skin.tag(SKIN_ITEM, Unlocks::Cosmetic(SKIN_OBJECT)),
            Some(false)
        );
        assert_eq!(
            owns_skin.tag(STONE, Unlocks::Cosmetic(PET_SKIN)),
            Some(false)
        );
        // The unlocked skin itself is owned too.
        assert_eq!(owns_skin.tag(SKIN_OBJECT, Unlocks::Nothing), Some(false));
        // An unlocker whose target is not unlocked carries no tag.
        let not_owned = unlocks(&[], &[], &[]);
        assert_eq!(
            not_owned.tag(SKIN_ITEM, Unlocks::Cosmetic(SKIN_OBJECT)),
            None
        );
        assert_eq!(not_owned.tag(STONE, Unlocks::Cosmetic(PET_SKIN)), None);
    }

    #[test]
    fn owned_tag_marks_blueprints_gold_or_green_by_forge() {
        // The forge lists unlocked *items*, so the blueprint is matched through
        // the item it unlocks.
        const BLUEPRINT: i32 = 40000;
        const UNLOCKED_ITEM: i32 = 8386;
        let regular_only = unlocks(&[], &[UNLOCKED_ITEM], &[]);
        assert_eq!(
            regular_only.tag(BLUEPRINT, Unlocks::ForgeItem(UNLOCKED_ITEM)),
            Some(false)
        );
        let both = unlocks(&[], &[UNLOCKED_ITEM], &[UNLOCKED_ITEM]);
        assert_eq!(
            both.tag(BLUEPRINT, Unlocks::ForgeItem(UNLOCKED_ITEM)),
            Some(true)
        );
        // Unlocked in neither forge: no tag, even though the item is forge gear.
        let neither = unlocks(&[], &[], &[]);
        assert_eq!(
            neither.tag(BLUEPRINT, Unlocks::ForgeItem(UNLOCKED_ITEM)),
            None
        );
        // A seasonal entry alone still counts as owned: seasonal unlocks are
        // account-wide.
        let seasonal_only = unlocks(&[], &[], &[UNLOCKED_ITEM]);
        assert_eq!(
            seasonal_only.tag(BLUEPRINT, Unlocks::ForgeItem(UNLOCKED_ITEM)),
            Some(true)
        );
    }

    #[test]
    fn owned_unlocks_include_pet_skins_worn_by_pets() {
        // char/list has no pet-skin unlock list, so a pet wearing a skin is the
        // bulk evidence that the account owns it.
        let mut account_data = realmhound_core::vault::AccountData::default();
        let mut pet = realmhound_core::vault::CachedPet::default();
        pet.skin = 19140;
        account_data.characters_mut().regular_pets.insert(7, pet);

        let mut renderer = SpriteRenderer::new();
        renderer.update_owned_unlocks(&account_data);
        assert!(renderer.owned_unlocks.wardrobe.contains(&19140));
    }

    #[test]
    fn owned_unlocks_rebuild_from_account_data() {
        let mut account_data = realmhound_core::vault::AccountData::default();
        account_data.owned_wardrobe_ids = std::sync::Arc::new(vec![64979]);
        account_data.unlocked_blueprints_regular = std::sync::Arc::new(vec![8386]);
        account_data.unlocked_blueprints_seasonal = std::sync::Arc::new(vec![8386, 306]);
        let mut renderer = SpriteRenderer::new();
        renderer.update_owned_unlocks(&account_data);
        assert_eq!(renderer.owned_tag(64979), Some(false));
        assert_eq!(renderer.owned_unlocks.blueprints_seasonal.len(), 2);

        // The generation guard skips the rebuild, so a stale snapshot survives
        // without a bumped generation.
        renderer.owned_unlocks.wardrobe.clear();
        renderer.update_owned_unlocks(&account_data);
        assert!(renderer.owned_unlocks.wardrobe.is_empty());

        // A bumped generation rebuilds it.
        account_data.bump_generation();
        renderer.update_owned_unlocks(&account_data);
        assert!(renderer.owned_unlocks.wardrobe.contains(&64979));
    }

    #[test]
    fn owned_rarities_rebuild_when_character_view_changes() {
        use realmhound_core::api::character::EnchantSlots;
        use realmhound_core::vault::{AccountData, CachedCharacter, CharacterItem};

        let item = CharacterItem::with_enchant_slots(
            1228,
            EnchantSlots {
                filled: Vec::new(),
                empty: 1,
                locked: 0,
                ..Default::default()
            },
        );
        let mut account_data = AccountData::default();
        account_data
            .characters_mut()
            .characters
            .push(CachedCharacter {
                char_id: 1,
                equipment: vec![item],
                ..Default::default()
            });

        let mut renderer = SpriteRenderer::new();
        let account_gen = account_data.generation;
        renderer.update_owned_rarities(&account_data, (account_gen, 1, 1));
        assert_eq!(renderer.owned_rarities[&1228][1], 1);

        // A live inventory update removes the item but only advances the
        // character-view generation; the account generation is unchanged. The
        // map must still rebuild or the count stays stuck.
        account_data.characters_mut().characters[0]
            .equipment
            .clear();
        renderer.update_owned_rarities(&account_data, (account_gen, 2, 1));
        assert_eq!(renderer.owned_rarities.get(&1228).map_or(0, |c| c[1]), 0);
    }

    #[test]
    fn the_rarity_toggle_does_not_affect_the_owned_tag() {
        // The "Owned rarity" suppression is about equipment rarity counts in
        // other players' gear views; cosmetic/blueprint OWNED tags are separate
        // and always show.
        let mut renderer = SpriteRenderer::new();
        renderer.owned_unlocks = unlocks(&[64979], &[], &[]);
        assert_eq!(renderer.owned_tag(64979), Some(false));
        renderer.set_hide_owned_rarity(true);
        assert_eq!(renderer.owned_tag(64979), Some(false));
        renderer.set_hide_owned_rarity(false);
        assert_eq!(renderer.owned_tag(64979), Some(false));
    }

    #[test]
    fn test_sprite_renderer_new() {
        let renderer = SpriteRenderer::new();
        assert!(renderer.atlas_images.is_empty());
        assert!(renderer.raw_atlas.borrow().slots.is_empty());
    }

    #[test]
    fn evict_idle_mask_atlas_frees_atlas_3() {
        let Some(expired) = Instant::now().checked_sub(MASK_IDLE_EVICT + Duration::from_secs(1))
        else {
            return;
        };
        let ctx = egui::Context::default();
        let mut renderer = SpriteRenderer::new();
        renderer.load_state = AtlasLoadState::Ready;
        renderer
            .atlas_images
            .insert(3, DynamicImage::new_rgba8(8, 8));
        renderer.atlas_last_used.borrow_mut().insert(3, expired);

        assert!(renderer.poll_atlas_loading(&ctx));
        assert!(!renderer.atlas_images.contains_key(&3));
        assert!(!renderer.atlas_last_used.borrow().contains_key(&3));
    }

    #[test]
    fn dynamic_atlas_extrude_clamps_border_and_insets_uv() {
        let ctx = egui::Context::default();
        let mut atlas = DynamicAtlas::new_extruded("test_ext", TextureOptions::LINEAR, 64);
        let c00 = Color32::from_rgb(10, 20, 30);
        let c10 = Color32::from_rgb(40, 50, 60);
        let c01 = Color32::from_rgb(70, 80, 90);
        let c11 = Color32::from_rgb(100, 110, 120);
        let img = ColorImage {
            size: [2, 2],
            source_size: egui::vec2(2.0, 2.0),
            pixels: vec![c00, c10, c01, c11],
        };
        let extruded = DynamicAtlas::extrude_image(img.clone());
        assert_eq!(extruded.size, [4, 4]);
        // Corners duplicate nearest corner pixel
        assert_eq!(extruded.pixels[0], c00);
        assert_eq!(extruded.pixels[3], c10);
        assert_eq!(extruded.pixels[12], c01);
        assert_eq!(extruded.pixels[15], c11);
        // Inner 2x2 is preserved verbatim
        assert_eq!(extruded.pixels[5], c00);
        assert_eq!(extruded.pixels[6], c10);
        assert_eq!(extruded.pixels[9], c01);
        assert_eq!(extruded.pixels[10], c11);

        let slot = atlas.insert(&ctx, img);
        assert_eq!(slot.size, [2, 2]);
        // GUTTER=1 + inset=1 => inner starts at x=2, y=2 on a 64x64 page
        assert!((slot.uv.min.x - 2.0 / 64.0).abs() < 1e-6);
        assert!((slot.uv.min.y - 2.0 / 64.0).abs() < 1e-6);
        assert!((slot.uv.max.x - 4.0 / 64.0).abs() < 1e-6);
        assert!((slot.uv.max.y - 4.0 / 64.0).abs() < 1e-6);
    }

    #[test]
    fn char_atlas_pool_resets_at_frame_boundary_above_page_cap() {
        let ctx = egui::Context::default();
        let mut renderer = SpriteRenderer::new();
        renderer.load_state = AtlasLoadState::Ready;
        // Insert 3 large images (400x400 each) into the 512x512 char_outlined_atlas
        // to force 3 pages (> MAX_CHAR_ATLAS_PAGES = 2).
        for i in 0..3i32 {
            let img = ColorImage::new([400, 400], vec![Color32::WHITE; 400 * 400]);
            let slot = renderer.char_outlined_atlas.insert(&ctx, img);
            renderer.outlined_dir_cache.insert((i, 0, 1, 0, 0), slot);
        }
        assert_eq!(renderer.char_outlined_atlas.page_count(), 3);
        assert_eq!(renderer.outlined_dir_cache.len(), 3);

        assert!(renderer.poll_atlas_loading(&ctx));
        assert_eq!(renderer.char_outlined_atlas.page_count(), 0);
        assert!(renderer.outlined_dir_cache.is_empty());
    }

    #[test]
    fn char_atlas_pool_preserves_oversized_visible_working_set_without_thrashing() {
        let ctx = egui::Context::default();
        let mut renderer = SpriteRenderer::new();
        renderer.load_state = AtlasLoadState::Ready;

        // Frame 1: visible working set needs 5 pages (> default cap of 2).
        for i in 0..5i32 {
            let img = ColorImage::new([400, 400], vec![Color32::WHITE; 400 * 400]);
            let slot = renderer.char_outlined_atlas.insert(&ctx, img);
            renderer.outlined_dir_cache.insert((i, 0, 1, 0, 0), slot);
        }
        assert_eq!(renderer.char_outlined_atlas.page_count(), 5);

        // Frame 2 boundary: resets once to test whether the working set fits.
        assert!(renderer.poll_atlas_loading(&ctx));
        assert_eq!(renderer.char_outlined_atlas.page_count(), 0);

        // Frame 2 draw: active view rebuilds the 5 pages.
        for i in 0..5i32 {
            let img = ColorImage::new([400, 400], vec![Color32::WHITE; 400 * 400]);
            let slot = renderer.char_outlined_atlas.insert(&ctx, img);
            renderer.outlined_dir_cache.insert((i, 0, 1, 0, 0), slot);
        }
        assert_eq!(renderer.char_outlined_atlas.page_count(), 5);

        // Frame 3+ boundaries: adaptive cap expands to 5, so ZERO thrashing!
        for _ in 0..5 {
            assert!(renderer.poll_atlas_loading(&ctx));
            assert_eq!(renderer.char_outlined_atlas.page_count(), 5);
            assert_eq!(renderer.outlined_dir_cache.len(), 5);
        }
    }

    #[test]
    fn get_atlas_image_refreshes_eviction_timer() {
        let Some(expired) =
            Instant::now().checked_sub(PRIMARY_ATLAS_IDLE_EVICT + Duration::from_secs(1))
        else {
            return;
        };
        let ctx = egui::Context::default();
        let mut renderer = SpriteRenderer::new();
        renderer.load_state = AtlasLoadState::Ready;
        renderer
            .atlas_images
            .insert(2, DynamicImage::new_rgba8(8, 8));
        renderer.atlas_last_used.borrow_mut().insert(2, expired);

        // Reading through `get_atlas_image` must refresh the timer.
        assert!(renderer.get_atlas_image(2).is_some());
        assert!(renderer.poll_atlas_loading(&ctx));
        assert!(renderer.atlas_images.contains_key(&2));
    }

    #[test]
    fn checked_region_accepts_edge_touching_region() {
        assert_eq!(
            SpriteRenderer::checked_region(8184, 4088, 8, 8, 8192, 4096),
            Some((8184, 4088, 8, 8))
        );
    }

    #[test]
    fn checked_region_rejects_lower_edge_overflow() {
        assert_eq!(
            SpriteRenderer::checked_region(1444, 4089, 8, 8, 8192, 4096),
            None
        );
    }

    #[test]
    fn checked_region_rejects_negative_coordinates() {
        assert_eq!(
            SpriteRenderer::checked_region(-1, 0, 8, 8, 8192, 4096),
            None
        );
        assert_eq!(
            SpriteRenderer::checked_region(0, -1, 8, 8, 8192, 4096),
            None
        );
    }

    #[test]
    fn checked_region_rejects_invalid_size() {
        assert_eq!(SpriteRenderer::checked_region(0, 0, 0, 8, 8192, 4096), None);
        assert_eq!(
            SpriteRenderer::checked_region(0, 0, 8, -1, 8192, 4096),
            None
        );
        assert_eq!(
            SpriteRenderer::checked_region(8190, 0, i32::MAX, 8, 8192, 4096),
            None
        );
    }

    #[test]
    fn fast_glow_matches_reference_byte_for_byte() {
        // Synthetic 8x8 cross sprite with transparent corners.
        let mut sprite = RgbaImage::new(8, 8);
        for y in 2..6 {
            for x in 1..7 {
                sprite.put_pixel(x, y, Rgba([200, 100, 50, 255]));
            }
        }
        for y in 1..7 {
            for x in 3..5 {
                sprite.put_pixel(x, y, Rgba([200, 100, 50, 255]));
            }
        }

        let glow_color = Color32::from_rgb(255, 200, 50);
        let glow_size = 7u8;
        let target_size = 32u32;
        let peak_alpha = 60.0f32;

        // Reference implementation
        let scaled_sprite =
            image::imageops::resize(&sprite, 32, 32, image::imageops::FilterType::Nearest);
        let padding = glow_size as u32;
        let w = 32 + padding * 2;
        let h = 32 + padding * 2;
        let mut base = RgbaImage::new(w, h);
        for y in 0..32 {
            for x in 0..32 {
                base.put_pixel(x + padding, y + padding, *scaled_sprite.get_pixel(x, y));
            }
        }
        let mut edges = RgbaImage::new(w, h);
        for y in 1..(h - 1) {
            for x in 1..(w - 1) {
                if base.get_pixel(x, y)[3] == 0
                    && [
                        base.get_pixel(x + 1, y)[3],
                        base.get_pixel(x - 1, y)[3],
                        base.get_pixel(x, y + 1)[3],
                        base.get_pixel(x, y - 1)[3],
                    ]
                    .iter()
                    .any(|&a| a > 0)
                {
                    edges.put_pixel(x, y, Rgba([255, 255, 255, 255]));
                }
            }
        }
        let mut glow = RgbaImage::new(w, h);
        let gsi = glow_size as i32;
        for y in 0..h {
            for x in 0..w {
                if edges.get_pixel(x, y)[3] > 0 {
                    for dy in -gsi..=gsi {
                        for dx in -gsi..=gsi {
                            let nx = x as i32 + dx;
                            let ny = y as i32 + dy;
                            if nx >= 0 && ny >= 0 && (nx as u32) < w && (ny as u32) < h {
                                let dist_sq = dx * dx + dy * dy;
                                if dist_sq <= gsi * gsi {
                                    let a = ((1.0 - (dist_sq as f32).sqrt() / glow_size as f32)
                                        * peak_alpha)
                                        as u8;
                                    let ex = glow.get_pixel(nx as u32, ny as u32)[3];
                                    glow.put_pixel(
                                        nx as u32,
                                        ny as u32,
                                        Rgba([
                                            glow_color.r(),
                                            glow_color.g(),
                                            glow_color.b(),
                                            ex.max(a),
                                        ]),
                                    );
                                }
                            }
                        }
                    }
                }
            }
        }
        for y in 0..h {
            for x in 0..w {
                if base.get_pixel(x, y)[3] > 0 {
                    glow.put_pixel(x, y, Rgba([0, 0, 0, 0]));
                }
            }
        }
        let expected = ColorImage::from_rgba_unmultiplied([w as usize, h as usize], glow.as_raw());
        let actual = SpriteRenderer::build_glow_image(
            &sprite,
            glow_color,
            glow_size,
            target_size,
            peak_alpha,
        )
        .unwrap();

        assert_eq!(actual.size, expected.size);
        assert_eq!(actual.pixels, expected.pixels);
    }
}
