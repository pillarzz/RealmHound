//! Trophy Hall panel - unified item-collection tracker across all dungeons.
//!
//! An item is "Unlocked" if it has been recorded by RealmHound Loot History,
//! found in an imported RealmShark log, or is currently stored somewhere on
//! the account (character, vault, gift chest, etc). Otherwise it's shown
//! darkened as "Not Unlocked".
use crate::ui_ext::HoverTooltipExt;
use eframe::egui::{self, Color32, RichText, ScrollArea};
use realmhound_core::{
    assets::{dungeon_difficulty, get_asset_manager, get_dungeon_portal_map},
    loot::{DungeonItemStat, LootDatabase, MobItemStat},
    realmshark_import::{self, RealmSharkStats},
    stats::{
        collections::ALL_DUNGEONS,
        dungeon_collection::{
            build_collection_for_dungeon, CollectionItem, DungeonCollectionDef, ItemGroup,
        },
        dungeon_snapshot::build_dungeon_snapshot,
    },
    vault::AccountData,
};
use std::collections::{HashMap, HashSet};

use crate::async_slot::AsyncSlot;
use crate::panels::missions::attach_dungeon_tooltip;
use crate::panels::{AppAction, Panel, PanelContext};
use crate::rendering::rarity::{has_no_enchant_slots, rarity_name, restricted_rarities};
use crate::rendering::SpriteRenderer;
use realmhound_core::combat::{CombatDatabase, DungeonTimeTotal};
use std::path::PathBuf;
use std::time::{Duration, Instant};

const TROPHY_ASYNC_RETRY_DELAY: Duration = Duration::from_secs(1);

type TrophyRefreshKey = (crate::panels::DataRevisions, u64, DataSource);

struct TrophyRefreshResult {
    key: TrophyRefreshKey,
    dungeon_counts: Vec<(String, i64)>,
    dungeon_times: Vec<DungeonTimeTotal>,
    distinct_items: Vec<(i32, String)>,
    rarity_breakdowns: HashMap<i32, Vec<(i32, i64)>>,
}

struct TrophyDetailResult {
    dungeon_name: String,
    rs_keys: Vec<String>,
    items: Vec<DungeonItemStat>,
    mob_items: Vec<MobItemStat>,
    rarity_breakdowns: HashMap<i32, Vec<(i32, i64)>>,
}

// ---------------------------------------------------------------------------
// Types
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ViewMode {
    List,
    Icon,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SortOrder {
    AlphaAsc,
    DifficultyAsc,
    DifficultyDesc,
}

/// Which tracked-loot source(s) feed drop counts, the detail page breakdown,
/// and the tracked-loot half of the Unlocked rule. Account ownership always
/// counts toward Unlocked regardless of this selector.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DataSource {
    RealmHound,
    RealmShark,
    Both,
}

impl DataSource {
    /// Stable string key for persistence in settings.
    pub fn as_key(self) -> &'static str {
        match self {
            DataSource::RealmHound => "realmhound",
            DataSource::RealmShark => "realmshark",
            DataSource::Both => "both",
        }
    }

    /// Parse a persisted key; unknown values fall back to `None` (default source).
    pub fn from_key(key: &str) -> Option<Self> {
        match key {
            "realmhound" => Some(DataSource::RealmHound),
            "realmshark" => Some(DataSource::RealmShark),
            "both" => Some(DataSource::Both),
            _ => None,
        }
    }
}

#[derive(Debug, Clone)]
enum Page {
    Index,
    Detail { name: String },
}

/// A row in the index grid.
#[derive(Debug, Clone)]
struct IndexRow {
    name: String,
    /// Raw dungeon names from loot DB that resolved to this display name.
    /// Used for detail queries (DB stores raw names, not normalized).
    db_names: Vec<String>,
    /// RealmShark's own keys that resolved to this display name ("The Realm" for
    /// the "Realm" row). Kept so detail loading can find the imported dungeon
    /// under the spelling the import used.
    rs_keys: Vec<String>,
    total_items: u64,
    completions: i32,
    difficulty: Option<f32>,
    /// Total time spent in this dungeon (milliseconds), merged from the
    /// RealmHound per-dungeon counter and/or RealmShark import per the Data
    /// Source selector. 0 when unknown.
    time_ms: u64,
}

/// Cached detail data for the currently viewed dungeon.
#[derive(Debug, Clone)]
struct DetailCache {
    items: Vec<DungeonItemStat>,
    mob_items: Vec<MobItemStat>,
    /// Precomputed: which items can have enchantments (WEAPON/ABILITY/ARMOR/RING label)
    enchantable: HashSet<i32>,
    /// Precomputed rarity breakdowns: item_id -> [(enchant_count, drop_count)]
    rarity_breakdowns: std::collections::HashMap<i32, Vec<(i32, i64)>>,
}

// ---------------------------------------------------------------------------
// Panel
// ---------------------------------------------------------------------------

pub struct TrophyHallPanel {
    view_mode: ViewMode,
    sort: SortOrder,
    data_source: DataSource,
    page: Page,
    index_rows: Vec<IndexRow>,
    search_query: String,
    // Cache keys
    cached_data_revs: Option<crate::panels::DataRevisions>,
    cached_account_gen: u64,
    cached_data_source: Option<DataSource>,
    /// Set when a control changes that isn't covered by the cache keys above,
    /// forcing a rebuild on next refresh.
    force_rebuild: bool,
    column_count: u8,
    /// Show dungeons whose collection was intentionally emptied (duplicate
    /// drop tables, e.g. White Snake Invasion I/II). Off by default since
    /// these rows have no items to show, just completions.
    show_no_collection_dungeons: bool,
    /// List Legacy dungeons (the Time Chamber's retro dungeons, and the Legacy
    /// Heroic ones). On by default, matching the game's own Time Chamber hub.
    show_legacy_dungeons: bool,
    /// Show the highest discovered rarity gem on discovered items in the
    /// dungeon page's collection. On by default.
    show_item_rarities: bool,
    /// Dungeon name selected in the icon view, for keyboard navigation. The first
    /// visible tile is selected as soon as the view is shown.
    selected_icon: Option<String>,
    show_st: bool,
    show_ut: bool,
    show_shiny: bool,
    compact_view: bool,
    // Detail cache (tracked-loot breakdown on the detail page)
    detail_cache: Option<DetailCache>,
    // RealmShark import
    realmshark_data: Option<RealmSharkStats>,
    realmshark_load_attempted: bool,
    /// Explicit per-account RealmShark import path. `None` when no account is
    /// selected, which disables import, autoload, and RealmShark selection.
    realmshark_import_path: Option<std::path::PathBuf>,
    // Item collections
    collections: HashMap<String, DungeonCollectionDef>,
    obtained_items: HashSet<i32>,
    /// item_id -> set of enchant slot-counts (0-4) ever observed, merging loot
    /// history (gated by data_source) and current account ownership (always on).
    rarity_seen: HashMap<i32, HashSet<u8>>,
    /// Expanded sectioned dungeons (O3, Machine)
    expanded_collections: HashSet<String>,
    /// Whether we've applied the "expand all" default on first collection
    /// build. Only happens once so the user's manual collapses stick.
    expand_all_initialized: bool,
    /// Last `SortOrder` applied to `index_rows`; avoids re-sorting every frame.
    last_sorted_order: Option<SortOrder>,
    /// Last rendered dungeon-detail viewport size, reused by image clips.
    clip_viewport: egui::Vec2,
    /// Injected DB paths for background readers (empty in unit tests).
    loot_db_path: PathBuf,
    combat_db_path: PathBuf,
    /// Background refresh worker and key tracking to prevent livelock.
    refresh_slot: AsyncSlot<Result<TrophyRefreshResult, String>>,
    pending_refresh_key: Option<TrophyRefreshKey>,
    refresh_retry_at: Option<Instant>,
    /// Background detail worker.
    detail_slot: AsyncSlot<Result<TrophyDetailResult, String>>,
    detail_loading_dungeon: Option<String>,
    detail_retry_at: Option<Instant>,
}

impl TrophyHallPanel {
    pub fn new() -> Self {
        Self {
            view_mode: ViewMode::List,
            sort: SortOrder::DifficultyDesc,
            data_source: DataSource::RealmHound,
            page: Page::Index,
            index_rows: Vec::new(),
            search_query: String::new(),
            cached_data_revs: None,
            cached_account_gen: 0,
            cached_data_source: None,
            force_rebuild: false,
            column_count: 2,
            show_no_collection_dungeons: false,
            show_legacy_dungeons: true,
            show_item_rarities: true,
            selected_icon: None,
            show_st: true,
            show_ut: true,
            show_shiny: true,
            compact_view: false,
            detail_cache: None,
            realmshark_data: None,
            realmshark_load_attempted: false,
            realmshark_import_path: None,
            collections: HashMap::new(),
            obtained_items: HashSet::new(),
            rarity_seen: HashMap::new(),
            expanded_collections: HashSet::new(),
            expand_all_initialized: false,
            last_sorted_order: None,
            clip_viewport: egui::Vec2::ZERO,
            loot_db_path: PathBuf::new(),
            combat_db_path: PathBuf::new(),
            refresh_slot: AsyncSlot::new(),
            pending_refresh_key: None,
            refresh_retry_at: None,
            detail_slot: AsyncSlot::new(),
            detail_loading_dungeon: None,
            detail_retry_at: None,
        }
    }

    /// Inject explicit database paths for background read-only workers.
    pub fn set_database_paths(&mut self, loot_db_path: PathBuf, combat_db_path: PathBuf) {
        self.loot_db_path = loot_db_path;
        self.combat_db_path = combat_db_path;
    }

    /// Block until any background DB reader exits and releases its handles.
    pub fn drain_background_readers(&mut self) {
        self.refresh_slot.drain();
        self.detail_slot.drain();
        self.pending_refresh_key = None;
        self.detail_loading_dungeon = None;
    }

    // ------ Settings-menu accessors (Settings > Trophy Hall) ------

    pub fn data_source(&self) -> DataSource {
        self.data_source
    }

    pub fn set_data_source(&mut self, source: DataSource) {
        if self.data_source != source {
            self.data_source = source;
            self.refresh_slot.cancel();
            self.pending_refresh_key = None;
            self.refresh_retry_at = None;
            self.detail_slot.cancel();
            self.detail_loading_dungeon = None;
            self.detail_retry_at = None;
            self.detail_cache = None;
        }
    }

    pub fn realmshark_loaded(&self) -> bool {
        self.realmshark_data.is_some()
    }

    /// Bind the per-account RealmShark import path. `None` disables import,
    /// autoload, and RealmShark data-source selection (no account selected).
    pub fn set_realmshark_import_path(&mut self, path: Option<std::path::PathBuf>) {
        self.realmshark_import_path = path;
    }

    /// Whether a per-account RealmShark import path is bound (account selected).
    pub fn has_realmshark_path(&self) -> bool {
        self.realmshark_import_path.is_some()
    }

    pub fn compact_view_mut(&mut self) -> &mut bool {
        &mut self.compact_view
    }

    pub fn compact_view(&self) -> bool {
        self.compact_view
    }

    pub fn show_no_collection_dungeons_mut(&mut self) -> &mut bool {
        &mut self.show_no_collection_dungeons
    }

    pub fn show_no_collection_dungeons(&self) -> bool {
        self.show_no_collection_dungeons
    }

    pub fn show_legacy_dungeons_mut(&mut self) -> &mut bool {
        &mut self.show_legacy_dungeons
    }

    pub fn show_legacy_dungeons(&self) -> bool {
        self.show_legacy_dungeons
    }

    pub fn show_item_rarities_mut(&mut self) -> &mut bool {
        &mut self.show_item_rarities
    }

    pub fn show_item_rarities(&self) -> bool {
        self.show_item_rarities
    }

    /// Open a file picker for a RealmShark `dungeon.stats` file and import it to
    /// the selected account's import path. No-op when no account is selected.
    /// Switches the data source to `Both` on success, same as the old inline button.
    pub fn import_realmshark(&mut self) {
        let Some(dest) = self.realmshark_import_path.clone() else {
            tracing::warn!("[TROPHY] RealmShark import requires a selected account");
            return;
        };
        if let Some(path) = rfd::FileDialog::new()
            .add_filter("RealmShark Stats", &["stats"])
            .set_title("Select dungeon.stats file")
            .pick_file()
        {
            match realmshark_import::parse_dungeon_stats(&path) {
                Ok(stats) => {
                    let _ = realmshark_import::copy_to_import_dir(&path, &dest);
                    self.realmshark_data = Some(stats);
                    self.data_source = DataSource::Both;
                    self.refresh_slot.cancel();
                    self.pending_refresh_key = None;
                    self.refresh_retry_at = None;
                    self.detail_slot.cancel();
                    self.detail_loading_dungeon = None;
                    self.detail_retry_at = None;
                    self.detail_cache = None;
                    self.cached_data_source = None;
                }
                Err(e) => {
                    tracing::warn!("[TROPHY] Failed to import RealmShark stats: {}", e);
                }
            }
        }
    }

    fn poll_background_tasks(&mut self, account_data: &AccountData, ctx: &egui::Context) {
        if let Some(result) = self.refresh_slot.poll() {
            self.pending_refresh_key = None;
            match result {
                Ok(data) => {
                    if data.key.2 != self.data_source {
                        return;
                    }
                    self.apply_index_data(data.dungeon_counts, data.dungeon_times, account_data);
                    self.apply_collections_data(
                        data.distinct_items,
                        data.rarity_breakdowns,
                        account_data,
                    );
                    self.cached_data_revs = Some(data.key.0);
                    self.cached_account_gen = data.key.1;
                    self.cached_data_source = Some(data.key.2);
                    self.force_rebuild = false;
                    self.refresh_retry_at = None;
                    // Refresh open detail cache against updated db_names on next frame.
                    if matches!(self.page, Page::Detail { .. }) {
                        self.detail_slot.cancel();
                        self.detail_loading_dungeon = None;
                        self.detail_cache = None;
                    }
                }
                Err(e) => {
                    tracing::warn!("[TROPHY] background refresh failed: {e}");
                    let retry_at = Instant::now() + TROPHY_ASYNC_RETRY_DELAY;
                    self.refresh_retry_at = Some(retry_at);
                    ctx.request_repaint_after(TROPHY_ASYNC_RETRY_DELAY);
                }
            }
        }
        if let Some(result) = self.detail_slot.poll() {
            self.detail_loading_dungeon = None;
            match result {
                Ok(data) => {
                    self.detail_retry_at = None;
                    if matches!(&self.page, Page::Detail { name } if name == &data.dungeon_name) {
                        self.apply_detail_data(
                            data.items,
                            data.mob_items,
                            data.rarity_breakdowns,
                            &data.rs_keys,
                            &data.dungeon_name,
                        );
                    }
                }
                Err(e) => {
                    tracing::warn!("[TROPHY] background detail load failed: {e}");
                    let retry_at = Instant::now() + TROPHY_ASYNC_RETRY_DELAY;
                    self.detail_retry_at = Some(retry_at);
                    ctx.request_repaint_after(TROPHY_ASYNC_RETRY_DELAY);
                }
            }
        }
    }

    fn schedule_refresh_if_stale(
        &mut self,
        loot_db: Option<&LootDatabase>,
        account_data: &AccountData,
        account_epoch: u64,
        combat_db: Option<&CombatDatabase>,
        data_revs: crate::panels::DataRevisions,
        ctx: &egui::Context,
    ) {
        if !self.realmshark_load_attempted {
            if let Some(path) = self.realmshark_import_path.clone() {
                self.realmshark_load_attempted = true;
                if path.exists() {
                    self.realmshark_data = realmshark_import::parse_dungeon_stats(&path).ok();
                }
            }
        }

        let current_key: TrophyRefreshKey = (data_revs, account_epoch, self.data_source);
        let stale = self.cached_data_revs != Some(data_revs)
            || self.cached_account_gen != account_epoch
            || self.cached_data_source != Some(self.data_source)
            || self.force_rebuild;

        if !stale {
            return;
        }

        let include_realmhound =
            matches!(self.data_source, DataSource::RealmHound | DataSource::Both);

        // Use synchronous path when DB paths are unbound (tests) or no DB reads needed.
        if self.loot_db_path.as_os_str().is_empty() || !include_realmhound {
            self.refresh_if_stale(loot_db, account_data, account_epoch, combat_db, data_revs);
            return;
        }

        if self.refresh_slot.is_pending() && self.pending_refresh_key == Some(current_key) {
            return;
        }
        if let Some(retry_at) = self.refresh_retry_at {
            let now = Instant::now();
            if retry_at > now {
                ctx.request_repaint_after(retry_at.saturating_duration_since(now));
                return;
            }
            self.refresh_retry_at = None;
        }

        self.pending_refresh_key = Some(current_key);
        let loot_path = self.loot_db_path.clone();
        let combat_path = self.combat_db_path.clone();
        let has_combat = combat_db.is_some();
        self.refresh_slot
            .spawn("trophy-hall-refresh", ctx.clone(), move || {
                let loot_reader = LootDatabase::open_reader_at(&loot_path)
                    .map_err(|e| format!("open loot reader failed: {e}"))?;
                let dungeon_counts = loot_reader
                    .count_drops_by_dungeon()
                    .map_err(|e| format!("count_drops_by_dungeon failed: {e}"))?;
                let all_db_names: Vec<String> = dungeon_counts
                    .iter()
                    .map(|(name, _)| name)
                    .filter(|name| !name.is_empty() && !is_non_dungeon_location(name))
                    .cloned()
                    .collect();
                let distinct_items = loot_reader
                    .get_distinct_items()
                    .map_err(|e| format!("get_distinct_items failed: {e}"))?;
                let rarity_breakdowns = loot_reader
                    .all_rarity_breakdowns(&all_db_names)
                    .map_err(|e| format!("all_rarity_breakdowns failed: {e}"))?;
                let dungeon_times = if has_combat && !combat_path.as_os_str().is_empty() {
                    match CombatDatabase::open_reader_at(&combat_path) {
                        Ok(combat_reader) => {
                            combat_reader.dungeon_time_totals().unwrap_or_default()
                        }
                        Err(e) => {
                            tracing::warn!("[TROPHY] open combat reader failed: {e}");
                            Vec::new()
                        }
                    }
                } else {
                    Vec::new()
                };
                Ok(TrophyRefreshResult {
                    key: current_key,
                    dungeon_counts,
                    dungeon_times,
                    distinct_items,
                    rarity_breakdowns,
                })
            });
    }

    fn refresh_if_stale(
        &mut self,
        loot_db: Option<&LootDatabase>,
        account_data: &AccountData,
        account_epoch: u64,
        combat_db: Option<&realmhound_core::combat::CombatDatabase>,
        data_revs: crate::panels::DataRevisions,
    ) {
        // Auto-load RealmShark data from the selected account's import path.
        if !self.realmshark_load_attempted {
            if let Some(path) = self.realmshark_import_path.clone() {
                self.realmshark_load_attempted = true;
                if path.exists() {
                    self.realmshark_data = realmshark_import::parse_dungeon_stats(&path).ok();
                }
            }
        }

        let stale = self.cached_data_revs != Some(data_revs)
            || self.cached_account_gen != account_epoch
            || self.cached_data_source != Some(self.data_source)
            || self.force_rebuild;

        if !stale {
            return;
        }

        self.detail_cache = None;

        self.rebuild_index(loot_db, account_data, combat_db);

        self.cached_data_revs = Some(data_revs);
        self.cached_account_gen = account_epoch;
        self.cached_data_source = Some(self.data_source);
        self.force_rebuild = false;

        // Rebuild collections, obtained items, and rarity-seen map
        self.rebuild_collections(loot_db, account_data);
    }

    fn rebuild_collections(&mut self, loot_db: Option<&LootDatabase>, account_data: &AccountData) {
        let include_realmhound =
            matches!(self.data_source, DataSource::RealmHound | DataSource::Both);
        let distinct_items = if include_realmhound {
            loot_db
                .and_then(|db| db.get_distinct_items().ok())
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        let rarity_breakdowns = if include_realmhound {
            let all_db_names: Vec<String> = self
                .index_rows
                .iter()
                .flat_map(|r| r.db_names.clone())
                .collect();
            loot_db
                .and_then(|db| db.all_rarity_breakdowns(&all_db_names).ok())
                .unwrap_or_default()
        } else {
            HashMap::new()
        };
        self.apply_collections_data(distinct_items, rarity_breakdowns, account_data);
    }

    fn apply_collections_data(
        &mut self,
        distinct_items: Vec<(i32, String)>,
        rarity_breakdowns: HashMap<i32, Vec<(i32, i64)>>,
        account_data: &AccountData,
    ) {
        // Build collection definitions for any dungeon not yet cached
        for row in &self.index_rows {
            if !self.collections.contains_key(&row.name) {
                let col = build_collection_for_dungeon(&row.name);
                self.collections.insert(row.name.clone(), col);
            }
        }

        // Default to "Expand All" the first time collections are available,
        // so the page opens fully expanded instead of requiring a manual click.
        if !self.expand_all_initialized && !self.collections.is_empty() {
            self.expand_all_initialized = true;
            for (name, col) in &self.collections {
                if col.is_sectioned() || col.items.len() > MAX_INLINE_COLLECTION_ITEMS {
                    self.expanded_collections.insert(name.clone());
                }
            }
        }

        let include_realmhound =
            matches!(self.data_source, DataSource::RealmHound | DataSource::Both);
        let include_realmshark =
            matches!(self.data_source, DataSource::RealmShark | DataSource::Both);

        // Unlocked = tracked loot (per Data Source selector) OR currently on account (always on).
        self.obtained_items.clear();
        if include_realmhound {
            self.obtained_items
                .extend(distinct_items.iter().map(|(id, _)| *id));
        }
        if include_realmshark {
            if let Some(rs) = &self.realmshark_data {
                for dungeon in rs.dungeons.values() {
                    for item in &dungeon.items {
                        self.obtained_items.insert(item.item_id);
                    }
                }
            }
        }
        Self::collect_owned_item_ids(account_data, &mut self.obtained_items);

        // Rarity-seen: which enchant slot-counts have ever been observed per item,
        // merging loot-history rarity breakdowns (RealmHound only, gated by selector)
        // with currently-owned instances' enchant counts (always on).
        self.rarity_seen.clear();
        if include_realmhound {
            for (item_id, counts) in rarity_breakdowns {
                let entry = self.rarity_seen.entry(item_id).or_default();
                for (slots, _count) in counts {
                    entry.insert(slots.clamp(0, 4) as u8);
                }
            }
        }
        Self::collect_owned_item_rarities(account_data, &mut self.rarity_seen);
    }

    fn collect_owned_item_ids(account_data: &AccountData, out: &mut HashSet<i32>) {
        // Living characters + graveyard: a character's items remain part of the
        // account's history after death.
        for ch in account_data
            .characters
            .characters
            .iter()
            .chain(account_data.characters.get_dead_characters())
        {
            let all_items = ch
                .equipment
                .iter()
                .chain(ch.inventory.iter())
                .chain(ch.backpack.iter())
                .chain(ch.backpack_ext.iter())
                .chain(ch.belt.iter());
            for item in all_items {
                if item.item_id > 0 {
                    out.insert(item.item_id);
                }
            }
        }
        for vault in [&account_data.regular_vault, &account_data.seasonal_vault] {
            let all_items = vault
                .vault_items
                .iter()
                .chain(vault.material_items.iter())
                .chain(vault.gift_items.iter())
                .chain(vault.potion_items.iter())
                .chain(vault.spoils_items.iter());
            for item in all_items {
                if item.item_id > 0 {
                    out.insert(item.item_id);
                }
            }
        }
    }

    /// item_id -> set of enchant slot-counts observed on any currently-owned instance
    /// (living + graveyard characters, both vaults).
    fn collect_owned_item_rarities(
        account_data: &AccountData,
        out: &mut HashMap<i32, HashSet<u8>>,
    ) {
        fn add(item_id: i32, enchant_count: usize, out: &mut HashMap<i32, HashSet<u8>>) {
            if item_id > 0 {
                out.entry(item_id)
                    .or_default()
                    .insert(enchant_count.min(4) as u8);
            }
        }

        for ch in account_data
            .characters
            .characters
            .iter()
            .chain(account_data.characters.get_dead_characters())
        {
            let all_items = ch
                .equipment
                .iter()
                .chain(ch.inventory.iter())
                .chain(ch.backpack.iter())
                .chain(ch.backpack_ext.iter())
                .chain(ch.belt.iter());
            for item in all_items {
                add(item.item_id, item.total_enchant_slots(), out);
            }
        }
        for vault in [&account_data.regular_vault, &account_data.seasonal_vault] {
            let all_items = vault
                .vault_items
                .iter()
                .chain(vault.material_items.iter())
                .chain(vault.gift_items.iter())
                .chain(vault.potion_items.iter())
                .chain(vault.spoils_items.iter());
            for item in all_items {
                add(item.item_id, item.total_enchant_slots(), out);
            }
        }
    }

    fn rebuild_index(
        &mut self,
        loot_db: Option<&LootDatabase>,
        account_data: &AccountData,
        combat_db: Option<&realmhound_core::combat::CombatDatabase>,
    ) {
        let include_realmhound =
            matches!(self.data_source, DataSource::RealmHound | DataSource::Both);
        let dungeon_counts = if include_realmhound {
            loot_db
                .and_then(|db| db.count_drops_by_dungeon().ok())
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        let dungeon_times = if include_realmhound {
            combat_db
                .and_then(|db| db.dungeon_time_totals().ok())
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        self.apply_index_data(dungeon_counts, dungeon_times, account_data);
    }

    fn apply_index_data(
        &mut self,
        dungeon_counts: Vec<(String, i64)>,
        dungeon_times: Vec<DungeonTimeTotal>,
        account_data: &AccountData,
    ) {
        let asset_mgr = get_asset_manager();
        let portal_map = get_dungeon_portal_map();
        self.index_rows.clear();

        let include_realmhound =
            matches!(self.data_source, DataSource::RealmHound | DataSource::Both);
        let include_realmshark =
            matches!(self.data_source, DataSource::RealmShark | DataSource::Both);

        let mut merged: std::collections::HashMap<String, IndexRow> =
            std::collections::HashMap::new();

        // RealmHound DB drop counts
        if include_realmhound {
            for (raw_name, count) in &dungeon_counts {
                if raw_name.is_empty() || is_non_dungeon_location(raw_name) {
                    continue;
                }
                let display = portal_map.normalize_dungeon_name(raw_name);
                let registry = realmhound_core::stats::dungeon_registry::get_dungeon_registry();
                let canonical = registry.normalize(&display);
                let entry = merged.entry(canonical.clone()).or_insert_with(|| IndexRow {
                    name: canonical.clone(),
                    db_names: Vec::new(),
                    rs_keys: Vec::new(),
                    total_items: 0,
                    completions: 0,
                    difficulty: dungeon_difficulty(&canonical),
                    time_ms: 0,
                });
                entry.total_items += *count as u64;
                entry.db_names.push(raw_name.clone());
            }
        }

        // RealmShark imported drop counts
        if include_realmshark {
            if let Some(rs) = &self.realmshark_data {
                let registry = realmhound_core::stats::dungeon_registry::get_dungeon_registry();
                for (raw_key, dungeon) in &rs.dungeons {
                    // RealmShark keeps its own spellings ("The Realm", "Vault"),
                    // so run them through the same normalization as the drop rows
                    // above: otherwise "The Realm" would appear beside
                    // RealmHound's "Realm" as a second, empty-looking row.
                    let display = portal_map.normalize_dungeon_name(raw_key);
                    let canonical = registry.normalize(&display);
                    if is_non_dungeon_location(&display) {
                        continue;
                    }
                    let entry = merged.entry(canonical.clone()).or_insert_with(|| IndexRow {
                        name: canonical.clone(),
                        db_names: Vec::new(),
                        rs_keys: Vec::new(),
                        total_items: 0,
                        completions: 0,
                        difficulty: dungeon_difficulty(&canonical),
                        time_ms: 0,
                    });
                    let item_total: i64 = dungeon.items.iter().map(|i| i.total_count).sum();
                    entry.total_items += item_total as u64;
                    entry.completions += dungeon.completions;
                    entry.rs_keys.push(raw_key.clone());
                }
            }
        }

        // Completions from the account snapshot PCStats (summed across living +
        // graveyard characters) when RealmHound is a selected source; RealmShark
        // completions were already added above. Difficulty always comes from the
        // snapshot regardless of source.
        let snapshot_rows = build_dungeon_snapshot(account_data, &asset_mgr);
        for snap in &snapshot_rows {
            let entry = merged
                .entry(snap.dungeon_name.clone())
                .or_insert_with(|| IndexRow {
                    name: snap.dungeon_name.clone(),
                    db_names: Vec::new(),
                    rs_keys: Vec::new(),
                    total_items: 0,
                    completions: 0,
                    difficulty: snap.difficulty,
                    time_ms: 0,
                });
            if include_realmhound {
                entry.completions += snap.total_completions;
            }
            if entry.difficulty.is_none() {
                entry.difficulty = snap.difficulty;
            }
        }

        self.index_rows = merged.into_values().collect();

        // Merge "Remnant of the Void" into "The Void" - PCStats already counts
        // completions for both under a single "The Void" stat, so keeping them
        // as separate rows would be misleading.
        Self::merge_remnant_into_void(&mut self.index_rows);

        let seen: HashSet<String> = self.index_rows.iter().map(|r| r.name.clone()).collect();
        for d in ALL_DUNGEONS.iter() {
            if seen.contains(d.name) {
                continue;
            }
            if d.name == "Remnant of the Void" {
                continue;
            }
            self.index_rows.push(IndexRow {
                name: d.name.to_string(),
                db_names: Vec::new(),
                rs_keys: Vec::new(),
                total_items: 0,
                completions: 0,
                difficulty: dungeon_difficulty(d.name),
                time_ms: 0,
            });
        }

        // "Realm" (Biome Whites / Event Whites / etc.) is a permanent category
        // that should always be visible, even with zero tracked drops or owned
        // items - it has no PCStats completion field so it's not in ALL_DUNGEONS.
        if !seen.contains("Realm") {
            self.index_rows.push(IndexRow {
                name: "Realm".to_string(),
                db_names: Vec::new(),
                rs_keys: Vec::new(),
                total_items: 0,
                completions: 0,
                difficulty: dungeon_difficulty("Realm"),
                time_ms: 0,
            });
        }

        // Time spent per dungeon: RealmHound counter and/or RealmShark import,
        // keyed to the same canonical row names used above.
        let mut time_by_dungeon: std::collections::HashMap<String, u64> =
            std::collections::HashMap::new();
        let registry = realmhound_core::stats::dungeon_registry::get_dungeon_registry();
        if include_realmhound {
            for t in dungeon_times {
                if t.total_time_ms <= 0 {
                    continue;
                }
                let display = portal_map.normalize_dungeon_name(&t.dungeon);
                let canonical = registry.normalize(&display);
                *time_by_dungeon.entry(canonical).or_insert(0) += t.total_time_ms as u64;
            }
        }
        if include_realmshark {
            if let Some(rs) = &self.realmshark_data {
                for (raw_key, dungeon) in &rs.dungeons {
                    if dungeon.total_time_ms > 0 {
                        // Same normalization as the item totals above: RealmShark
                        // spells the key its own way ("The Realm").
                        let display = portal_map.normalize_dungeon_name(raw_key);
                        let canonical = registry.normalize(&display);
                        *time_by_dungeon.entry(canonical).or_insert(0) +=
                            dungeon.total_time_ms as u64;
                    }
                }
            }
        }
        if !time_by_dungeon.is_empty() {
            for row in &mut self.index_rows {
                if let Some(ms) = time_by_dungeon.get(&row.name) {
                    row.time_ms = *ms;
                }
            }
        }

        self.sort_index();
    }

    fn merge_remnant_into_void(rows: &mut Vec<IndexRow>) {
        let remnant_idx = rows.iter().position(|r| r.name == "Remnant of the Void");
        let void_idx = rows.iter().position(|r| r.name == "The Void");
        match (remnant_idx, void_idx) {
            (Some(ri), Some(vi)) => {
                let remnant = rows.remove(ri);
                let vi = if ri < vi { vi - 1 } else { vi };
                rows[vi].total_items += remnant.total_items;
                rows[vi].completions += remnant.completions;
                rows[vi].db_names.extend(remnant.db_names);
                rows[vi].rs_keys.extend(remnant.rs_keys);
            }
            (Some(ri), None) => {
                // Rename Remnant to The Void
                rows[ri].name = "The Void".to_string();
                rows[ri].difficulty = dungeon_difficulty("The Void");
            }
            _ => {}
        }
    }

    fn sort_index(&mut self) {
        self.last_sorted_order = Some(self.sort);
        match self.sort {
            SortOrder::DifficultyDesc => {
                self.index_rows.sort_by(|a, b| {
                    let da = a.difficulty.unwrap_or(-1.0);
                    let db = b.difficulty.unwrap_or(-1.0);
                    db.partial_cmp(&da)
                        .unwrap_or(std::cmp::Ordering::Equal)
                        .then_with(|| a.name.cmp(&b.name))
                });
            }
            SortOrder::DifficultyAsc => {
                self.index_rows.sort_by(|a, b| {
                    let da = a.difficulty.unwrap_or(f32::MAX);
                    let db = b.difficulty.unwrap_or(f32::MAX);
                    da.partial_cmp(&db)
                        .unwrap_or(std::cmp::Ordering::Equal)
                        .then_with(|| a.name.cmp(&b.name))
                });
            }
            SortOrder::AlphaAsc => {
                self.index_rows.sort_by(|a, b| a.name.cmp(&b.name));
            }
        }
    }

    fn schedule_load_detail(
        &mut self,
        db_names: &[String],
        rs_keys: &[String],
        loot_db: Option<&LootDatabase>,
        dungeon_name: &str,
        ctx: &egui::Context,
    ) {
        let include_realmhound =
            matches!(self.data_source, DataSource::RealmHound | DataSource::Both);
        if self.loot_db_path.as_os_str().is_empty() || !include_realmhound {
            self.load_detail(db_names, rs_keys, loot_db, dungeon_name);
            return;
        }
        if self.detail_slot.is_pending()
            && self.detail_loading_dungeon.as_deref() == Some(dungeon_name)
        {
            return;
        }
        if let Some(retry_at) = self.detail_retry_at {
            let now = Instant::now();
            if retry_at > now {
                ctx.request_repaint_after(retry_at.saturating_duration_since(now));
                return;
            }
            self.detail_retry_at = None;
        }
        self.detail_cache = None;
        self.detail_loading_dungeon = Some(dungeon_name.to_string());
        let loot_path = self.loot_db_path.clone();
        let db_names = db_names.to_vec();
        let rs_keys = rs_keys.to_vec();
        let dungeon_owned = dungeon_name.to_string();
        self.detail_slot
            .spawn("trophy-hall-detail", ctx.clone(), move || {
                let reader = LootDatabase::open_reader_at(&loot_path)
                    .map_err(|e| format!("open loot reader failed: {e}"))?;
                let mut items = Vec::new();
                let mut mob_items = Vec::new();
                for raw_name in &db_names {
                    for item in reader
                        .items_by_dungeon(raw_name)
                        .map_err(|e| format!("items_by_dungeon failed: {e}"))?
                    {
                        if let Some(existing) = items
                            .iter_mut()
                            .find(|i: &&mut DungeonItemStat| i.item_id == item.item_id)
                        {
                            existing.total_count += item.total_count;
                        } else {
                            items.push(item);
                        }
                    }
                    for mob_item in reader
                        .items_by_dungeon_and_mob(raw_name)
                        .map_err(|e| format!("items_by_dungeon_and_mob failed: {e}"))?
                    {
                        if let Some(existing) = mob_items.iter_mut().find(|i: &&mut MobItemStat| {
                            i.mob_type == mob_item.mob_type && i.item_id == mob_item.item_id
                        }) {
                            existing.count += mob_item.count;
                        } else {
                            mob_items.push(mob_item);
                        }
                    }
                }
                let rarity_breakdowns = reader
                    .all_rarity_breakdowns(&db_names)
                    .map_err(|e| format!("all_rarity_breakdowns failed: {e}"))?;
                Ok(TrophyDetailResult {
                    dungeon_name: dungeon_owned,
                    rs_keys,
                    items,
                    mob_items,
                    rarity_breakdowns,
                })
            });
    }

    fn load_detail(
        &mut self,
        db_names: &[String],
        rs_keys: &[String],
        loot_db: Option<&LootDatabase>,
        dungeon_name: &str,
    ) {
        let include_realmhound =
            matches!(self.data_source, DataSource::RealmHound | DataSource::Both);
        let mut all_items = Vec::new();
        let mut all_mob_items = Vec::new();

        // RealmHound DB items
        if include_realmhound {
            if let Some(db) = loot_db {
                for raw_name in db_names {
                    for item in db.items_by_dungeon(raw_name).unwrap_or_default() {
                        if let Some(existing) = all_items
                            .iter_mut()
                            .find(|i: &&mut DungeonItemStat| i.item_id == item.item_id)
                        {
                            existing.total_count += item.total_count;
                        } else {
                            all_items.push(item);
                        }
                    }
                    for mob_item in db.items_by_dungeon_and_mob(raw_name).unwrap_or_default() {
                        if let Some(existing) =
                            all_mob_items.iter_mut().find(|i: &&mut MobItemStat| {
                                i.mob_type == mob_item.mob_type && i.item_id == mob_item.item_id
                            })
                        {
                            existing.count += mob_item.count;
                        } else {
                            all_mob_items.push(mob_item);
                        }
                    }
                }
            }
        }

        let rarity_breakdowns = if include_realmhound {
            loot_db
                .map(|db| db.all_rarity_breakdowns(db_names).unwrap_or_default())
                .unwrap_or_default()
        } else {
            HashMap::new()
        };
        self.apply_detail_data(
            all_items,
            all_mob_items,
            rarity_breakdowns,
            rs_keys,
            dungeon_name,
        );
    }

    fn apply_detail_data(
        &mut self,
        mut all_items: Vec<DungeonItemStat>,
        mut all_mob_items: Vec<MobItemStat>,
        rarity_breakdowns: HashMap<i32, Vec<(i32, i64)>>,
        rs_keys: &[String],
        dungeon_name: &str,
    ) {
        let include_realmshark =
            matches!(self.data_source, DataSource::RealmShark | DataSource::Both);

        // RealmShark items
        if include_realmshark {
            if let Some(rs) = &self.realmshark_data {
                // The import keys the dungeon its own way ("The Realm" for the
                // "Realm" row), so use the keys the row was merged from; a row
                // built without an import falls back to its own name.
                let keys: Vec<&str> = if rs_keys.is_empty() {
                    vec![dungeon_name]
                } else {
                    rs_keys.iter().map(String::as_str).collect()
                };
                for key in keys {
                    let Some(dungeon) = rs.dungeons.get(key) else {
                        continue;
                    };
                    for item in &dungeon.items {
                        if let Some(existing) =
                            all_items.iter_mut().find(|i| i.item_id == item.item_id)
                        {
                            existing.total_count += item.total_count;
                        } else {
                            all_items.push(item.clone());
                        }
                    }
                    for mob_item in &dungeon.mob_items {
                        if let Some(existing) = all_mob_items.iter_mut().find(|i| {
                            i.mob_type == mob_item.mob_type && i.item_id == mob_item.item_id
                        }) {
                            existing.count += mob_item.count;
                        } else {
                            all_mob_items.push(mob_item.clone());
                        }
                    }
                }
            }
        }

        let asset_mgr = get_asset_manager();
        let sort_key = |item_id: i32| {
            let rank = item_rarity_rank(item_id, asset_mgr);
            let (fame, feed) = asset_mgr
                .with_object(item_id, |o| (o.fame_bonus, o.feed_power))
                .unwrap_or((0, 0));
            (
                std::cmp::Reverse(rank),
                std::cmp::Reverse(fame),
                std::cmp::Reverse(feed),
            )
        };
        all_items.sort_by_cached_key(|a| sort_key(a.item_id));
        all_mob_items.sort_by_cached_key(|a| (a.mob_name.clone(), sort_key(a.item_id)));

        // Precompute enchantable set
        let mut enchantable = HashSet::new();
        let all_ids: HashSet<i32> = all_items
            .iter()
            .map(|i| i.item_id)
            .chain(all_mob_items.iter().map(|i| i.item_id))
            .collect();
        for &id in &all_ids {
            if asset_mgr
                .with_object(id, |obj| {
                    obj.labels
                        .split(',')
                        .any(|l| matches!(l, "WEAPON" | "ABILITY" | "ARMOR" | "RING"))
                })
                .unwrap_or(false)
            {
                enchantable.insert(id);
            }
        }

        self.detail_cache = Some(DetailCache {
            items: all_items,
            mob_items: all_mob_items,
            enchantable,
            rarity_breakdowns,
        });
    }

    // ------ Rendering ------

    /// The item-group and dungeon-list filters, shared by both pages' navigation
    /// bars so they keep the same place whether or not a dungeon page is open.
    /// Returns true when a persisted setting changed.
    fn render_filter_group(
        &mut self,
        ui: &mut egui::Ui,
        shadcn: &crate::shadcn_ui::Shadcn,
        sprites: &mut SpriteRenderer,
    ) -> bool {
        let mut changed = false;
        ui.label("Show:");
        shadcn
            .tgl(ui, &mut self.show_ut, RichText::new("UT").small())
            .hover_tip("Show Untiered (UT) items");
        shadcn
            .tgl(ui, &mut self.show_st, RichText::new("ST").small())
            .hover_tip("Show Set Tier (ST) items");
        sprites.shiny_toggle(ui, shadcn, &mut self.show_shiny, "Show Shiny items");

        // Checkboxes, not pills: the pills filter item categories inside a
        // collection, while these change which dungeons are listed or how the
        // dungeon page's collection is drawn.
        if ui
            .checkbox(&mut self.show_legacy_dungeons, "Legacy Dungeons")
            .hover_tip("List the Time Chamber's Legacy dungeons and their retro collections")
            .changed()
        {
            changed = true;
        }
        // Stored as "show dungeons with no collection", presented the other way
        // round so ticking the box hides them instead.
        let mut hide_without_collection = !self.show_no_collection_dungeons;
        if ui
            .checkbox(
                &mut hide_without_collection,
                "Hide dungeons without collections",
            )
            .hover_tip(
                "Hide dungeons whose collection is intentionally empty because their drops \
                 fully duplicate another dungeon's collection",
            )
            .changed()
        {
            self.show_no_collection_dungeons = !hide_without_collection;
            changed = true;
        }
        if ui
            .checkbox(
                &mut self.show_item_rarities,
                "Show discovered item rarities",
            )
            .hover_tip(
                "Show the highest discovered rarity gem on items in a dungeon page's collection",
            )
            .changed()
        {
            changed = true;
        }
        changed
    }

    /// Indices of the rows the active search and filters keep visible, in
    /// displayed order. The list, the icon grid and the dungeon page's
    /// Previous/Next buttons all read the ordering from here so they agree on
    /// what "previous" and "next" mean.
    fn visible_indices(&self) -> Vec<usize> {
        let query_lower = self.search_query.to_lowercase();
        let show_no_collection = self.show_no_collection_dungeons;
        let show_legacy = self.show_legacy_dungeons;
        let collections = &self.collections;
        self.index_rows
            .iter()
            .enumerate()
            .filter(|(_, r)| query_lower.is_empty() || r.name.to_lowercase().contains(&query_lower))
            .filter(|(_, r)| show_legacy || !is_legacy_dungeon(&r.name))
            .filter(|(_, r)| {
                show_no_collection
                    || collections
                        .get(&r.name)
                        .map(|c| !c.items.is_empty())
                        .unwrap_or(true)
            })
            .map(|(i, _)| i)
            .collect()
    }

    /// The loot-database names and RealmShark keys the merged row for `dungeon`
    /// was built from, so detail loading can query both sources under their own
    /// spellings. Both empty for a row that does not exist.
    fn row_source_keys(&self, dungeon: &str) -> (Vec<String>, Vec<String>) {
        self.index_rows
            .iter()
            .find(|r| r.name == dungeon)
            .map(|r| (r.db_names.clone(), r.rs_keys.clone()))
            .unwrap_or_default()
    }

    /// The dungeons surrounding the open one in the filtered list, as
    /// `(name, db_names)` pairs ready to hand to `load_detail`. `None` at either
    /// end disables that navigation button.
    fn detail_neighbours(
        &self,
        dungeon: &str,
    ) -> (Option<(String, Vec<String>)>, Option<(String, Vec<String>)>) {
        let visible = self.visible_indices();
        let Some(pos) = visible
            .iter()
            .position(|&i| self.index_rows[i].name == dungeon)
        else {
            return (None, None);
        };
        let at = |idx: usize| {
            let row = &self.index_rows[idx];
            Some((row.name.clone(), row.db_names.clone()))
        };
        (
            pos.checked_sub(1).and_then(at),
            visible.get(pos + 1).copied().and_then(at),
        )
    }

    fn render_index(&mut self, ui: &mut egui::Ui, ctx: &mut PanelContext) -> Vec<AppAction> {
        realmhound_core::prof_function!();
        let mut actions = Vec::new();
        let shadcn = ctx.shadcn;

        // Controls row: filters first (shared with the dungeon page, so they keep
        // the same place in both), then view mode + sort + search.
        shadcn.header_band(ui, shadcn.secondary_header_fill(), |ui| {
            shadcn.band_row(ui, |ui| {
                if self.render_filter_group(ui, shadcn, &mut ctx.sprite_renderer) {
                    actions.push(AppAction::SaveTrophyHallView);
                }
                ui.separator();
                ui.label("View:");
                egui::ComboBox::from_id_salt("dungeon_view_mode")
                    .selected_text(match self.view_mode {
                        ViewMode::List => "☰ List",
                        ViewMode::Icon => "⊞ Icon",
                    })
                    .width(70.0)
                    .show_ui(ui, |ui| {
                        ui.selectable_value(&mut self.view_mode, ViewMode::List, "☰ List");
                        ui.selectable_value(&mut self.view_mode, ViewMode::Icon, "⊞ Icon");
                    });
                ui.separator();
                ui.label("Sort:");
                egui::ComboBox::from_id_salt("dungeon_sort")
                    .selected_text(match self.sort {
                        SortOrder::AlphaAsc => "A-Z",
                        SortOrder::DifficultyAsc => "Difficulty ↑",
                        SortOrder::DifficultyDesc => "Difficulty ↓",
                    })
                    .show_ui(ui, |ui| {
                        ui.selectable_value(&mut self.sort, SortOrder::AlphaAsc, "A-Z");
                        ui.selectable_value(
                            &mut self.sort,
                            SortOrder::DifficultyAsc,
                            "Difficulty ↑",
                        );
                        ui.selectable_value(
                            &mut self.sort,
                            SortOrder::DifficultyDesc,
                            "Difficulty ↓",
                        );
                    });

                ui.separator();
                ui.label("🔍");
                ui.add(
                    egui::TextEdit::singleline(&mut self.search_query)
                        .desired_width(120.0)
                        .hint_text("Search..."),
                );

                ui.separator();
                if self.view_mode == ViewMode::List {
                    ui.label("Columns:");
                    egui::ComboBox::from_id_salt("dungeon_column_count")
                        .selected_text(format!("{}", self.column_count))
                        .width(40.0)
                        .show_ui(ui, |ui| {
                            for n in 1..=3u8 {
                                ui.selectable_value(&mut self.column_count, n, format!("{n}"));
                            }
                        });

                    let collapsible_names: Vec<&String> = self
                        .collections
                        .iter()
                        .filter(|(_, c)| {
                            c.is_sectioned() || c.items.len() > MAX_INLINE_COLLECTION_ITEMS
                        })
                        .map(|(name, _)| name)
                        .collect();
                    let all_expanded = !collapsible_names.is_empty()
                        && collapsible_names
                            .iter()
                            .all(|name| self.expanded_collections.contains(*name));

                    let label = if all_expanded {
                        "⏶ Collapse All"
                    } else {
                        "⏷ Expand All"
                    };
                    let hover = if all_expanded {
                        "Fold every collapsible collection"
                    } else {
                        "Unfold every collapsible collection"
                    };
                    if ui.button(label).hover_tip(hover).clicked() {
                        if all_expanded {
                            self.expanded_collections.clear();
                        } else {
                            for name in collapsible_names {
                                self.expanded_collections.insert(name.clone());
                            }
                        }
                    }
                    ui.separator();
                    crate::image_clip::clip_button_labeled(
                        ui,
                        crate::image_clip::ClipTarget::TrophyIndex,
                        ctx.image_clip,
                    );
                }
            });
        });

        if self.last_sorted_order != Some(self.sort) {
            realmhound_core::prof_scope!("dstats_sort");
            self.sort_index();
        }

        if self.index_rows.is_empty() {
            ui.centered_and_justified(|ui| {
                ui.label(
                    "No dungeon data available yet.\nCapture loot drops or load account data.",
                );
            });
            return actions;
        }

        match self.view_mode {
            ViewMode::List => self.render_list_view(ui, ctx),
            ViewMode::Icon => self.render_icon_view(ui, ctx),
        }

        actions
    }

    /// Estimated relative row-height weight (in wrapped-line units) for one
    /// index row in the list view, given how many icons fit per line at the
    /// current column width — matches `render_list_column`/
    /// `draw_collection_items_row` so balancing accounts for wrapped rows.
    fn estimated_row_weight(&self, row: &IndexRow, per_line: usize) -> usize {
        let Some(collection) = self.collections.get(&row.name) else {
            return 1;
        };
        let lines_for = |count: usize| -> usize {
            if count == 0 {
                return 1;
            }
            count.div_ceil(per_line).clamp(1, Self::MAX_ITEM_ROW_LINES)
        };
        let total = collection.items.len();
        let visible_total = self.visible_item_count(&collection.items);
        let collapsible = collection.is_sectioned() || total > MAX_INLINE_COLLECTION_ITEMS;
        if collapsible {
            if self.expanded_collections.contains(&row.name) {
                if let Some(sections) = &collection.sections {
                    1 + sections
                        .iter()
                        .map(|s| lines_for(self.visible_item_count(&s.items)))
                        .sum::<usize>()
                } else {
                    1 + lines_for(visible_total)
                }
            } else {
                1
            }
        } else {
            lines_for(visible_total)
        }
    }

    /// Rough number of icon slots ("Collection" column) that fit per line
    /// given the outer index-list column width, after subtracting the space
    /// used by the icon/name/comp/gravestone/% columns that precede it.
    /// Deliberately generous (covers the longest dungeon names, e.g. "Cave of
    /// a Thousand Treasures") so this slightly under-estimates rather than
    /// over-estimates available space — wrapping a little early is much less
    /// visually broken than silently overflowing past the column edge.
    const ICON_ROW_OVERHEAD: f32 = 370.0;
    fn icon_slots_per_line(col_width: f32) -> usize {
        let available = (col_width - Self::ICON_ROW_OVERHEAD).max(16.0);
        ((available / 17.0).floor() as usize).max(1)
    }

    /// Picks `num_columns - 1` split points for `indices` (kept in original
    /// order across all columns) that best balance estimated total
    /// row-height across the columns, so expanding a collapsible collection
    /// in one column doesn't leave it far taller than the others.
    fn balanced_split_points(
        &self,
        indices: &[usize],
        num_columns: usize,
        per_line: usize,
    ) -> Vec<usize> {
        let n = indices.len();
        let num_columns = num_columns.min(n.max(1)).max(1);
        if num_columns <= 1 {
            return Vec::new();
        }

        let weights: Vec<usize> = indices
            .iter()
            .map(|&i| self.estimated_row_weight(&self.index_rows[i], per_line))
            .collect();
        let mut prefix: Vec<usize> = Vec::with_capacity(n + 1);
        prefix.push(0);
        for &w in &weights {
            prefix.push(prefix.last().unwrap() + w);
        }
        let total = prefix[n];

        let mut splits: Vec<usize> = Vec::with_capacity(num_columns - 1);
        for col in 1..num_columns {
            let target = total as f32 * col as f32 / num_columns as f32;
            let prev = *splits.last().unwrap_or(&0);
            let lo = prev.max(col);
            let hi = n - (num_columns - col);
            let hi = hi.max(lo);

            let mut best = lo;
            let mut best_diff = f32::MAX;
            for i in lo..=hi {
                let diff = (prefix[i] as f32 - target).abs();
                if diff < best_diff {
                    best_diff = diff;
                    best = i;
                }
            }
            splits.push(best);
        }
        splits
    }

    fn render_list_view(&mut self, ui: &mut egui::Ui, ctx: &mut PanelContext) {
        self.render_list_view_with_clip(ui, ctx, None);
    }

    fn render_list_view_with_clip(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &mut PanelContext,
        clip: Option<&mut crate::image_clip::ClipRenderState>,
    ) {
        let portal_map = get_dungeon_portal_map();
        let filtered_indices: Vec<usize> = {
            realmhound_core::prof_scope!("dstats_filter");
            self.visible_indices()
        };

        let clip_mode = clip.is_some();
        let mut scroll_area = ScrollArea::vertical().auto_shrink(false);
        if let Some(clip) = clip.as_ref() {
            scroll_area = scroll_area
                .id_salt("image_clip_trophy_index_scroll")
                .scroll_bar_visibility(
                    egui::containers::scroll_area::ScrollBarVisibility::AlwaysHidden,
                )
                .vertical_scroll_offset(clip.offset.y);
        }
        let scroll_out = scroll_area.show(ui, |ui| {
            realmhound_core::prof_scope!("dstats_index_scroll_body");
            let mut navigate_to: Option<String> = None;

            let num_columns = (self.column_count as usize).clamp(1, 3);

            if num_columns <= 1 {
                let col_width = ui.available_width();
                self.render_list_column(
                    ui,
                    ctx,
                    &portal_map,
                    &filtered_indices,
                    &mut navigate_to,
                    col_width,
                );
            } else {
                let col_spacing = 3.0;
                // Reserve a right-hand margin so the last column's icon row
                // has breathing room before the true window edge, instead of
                // sitting flush against it.
                let right_margin = 24.0;
                let num_cols_f = num_columns as f32;
                let total_width = (ui.available_width() - right_margin).max(1.0);
                let col_width =
                    ((total_width - col_spacing * 2.0 * (num_cols_f - 1.0)) / num_cols_f).max(1.0);
                let per_line = Self::icon_slots_per_line(col_width);

                let splits = self.balanced_split_points(&filtered_indices, num_columns, per_line);
                let mut bounds = Vec::with_capacity(num_columns + 1);
                bounds.push(0);
                bounds.extend(splits);
                bounds.push(filtered_indices.len());

                // Top-aligned: plain `ui.horizontal` vertically centers children,
                // which misaligns columns whenever their content heights differ
                // (e.g. one column has an expanded collection the others don't).
                ui.with_layout(egui::Layout::left_to_right(egui::Align::TOP), |ui| {
                    // egui inserts its own `item_spacing.x` between every widget
                    // in a horizontal layout (and `Separator` reserves its own
                    // default 6px on top of that) -- none of which was accounted
                    // for in `col_width`'s math above. Left uncontrolled, that
                    // hidden spacing silently eats into the reserved right
                    // margin. Zero it out and give the separator an explicit
                    // width of exactly `col_spacing` so total gap width
                    // between columns matches `col_spacing * 2` precisely.
                    ui.spacing_mut().item_spacing.x = 0.0;
                    let mut clip_separator_x = Vec::new();
                    let top_y = ui.cursor().top();
                    for c in 0..(bounds.len() - 1) {
                        if c > 0 {
                            ui.add_space(col_spacing);
                            if clip_mode {
                                clip_separator_x.push(ui.cursor().left());
                            } else {
                                ui.add(egui::Separator::default().spacing(0.0));
                            }
                            ui.add_space(col_spacing);
                        }
                        let slice = &filtered_indices[bounds[c]..bounds[c + 1]];
                        // Reserve this column's exact share of width up front
                        // (rather than `ui.vertical`/`ui.scope`+`set_width`, which
                        // report only the space actually *used* back to the
                        // horizontal layout) so a column whose content is
                        // narrower than its share doesn't let a later column
                        // silently inherit the leftover width and overflow past
                        // the window edge.
                        ui.allocate_ui_with_layout(
                            egui::vec2(col_width, ui.available_height()),
                            egui::Layout::top_down(egui::Align::Min),
                            |ui| {
                                ui.set_width(col_width);
                                // Hard-clip horizontally to the reserved rect so any
                                // rounding or long "+N" label overflow is cut off
                                // instead of visually bleeding into the next column's
                                // space or the window's right-margin. Only clip the
                                // x-axis here -- intersecting with `ui.max_rect()`
                                // (whose height comes from the desired_size passed to
                                // `allocate_ui_with_layout` above) would bound the
                                // column's vertical clip rect to that fixed height,
                                // which silently caps how tall the ScrollArea thinks
                                // this column's content is and cuts off long expanded
                                // collections even though scrolling further should
                                // reveal them.
                                let mut clip_rect = ui.clip_rect();
                                let col_max_rect = ui.max_rect();
                                clip_rect.min.x = clip_rect.min.x.max(col_max_rect.min.x);
                                clip_rect.max.x = clip_rect.max.x.min(col_max_rect.max.x);
                                ui.set_clip_rect(clip_rect);
                                self.render_list_column(
                                    ui,
                                    ctx,
                                    &portal_map,
                                    slice,
                                    &mut navigate_to,
                                    col_width,
                                );
                            },
                        );
                    }
                    if clip_mode && !clip_separator_x.is_empty() {
                        let bottom_y = ui.min_rect().bottom();
                        let stroke = ui.visuals().widgets.noninteractive.bg_stroke;
                        for x in clip_separator_x {
                            ui.painter().vline(x, top_y..=bottom_y, stroke);
                        }
                    }
                });
            }

            // Reserve a little breathing room at the very bottom so the last
            // row's icons (e.g. a multi-line wrapped collection) don't sit
            // flush against -- or get clipped by -- the ScrollArea's measured
            // content edge.
            ui.add_space(12.0);

            if let Some(display_name) = navigate_to {
                self.selected_icon = Some(display_name.clone());
                let (db_names, rs_keys) = self.row_source_keys(&display_name);
                self.detail_slot.cancel();
                self.detail_loading_dungeon = None;
                self.detail_retry_at = None;
                self.page = Page::Detail {
                    name: display_name.clone(),
                };
                self.schedule_load_detail(
                    &db_names,
                    &rs_keys,
                    ctx.loot_database,
                    &display_name,
                    ui.ctx(),
                );
            }
        });
        if let Some(clip) = clip {
            clip.report.viewport_rect = scroll_out.inner_rect;
            clip.report.viewport_size = scroll_out.inner_rect.size();
            clip.report.content_size = scroll_out.content_size;
            clip.report.applied_offset = scroll_out.state.offset;
        }
    }

    fn render_list_column(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &mut PanelContext,
        portal_map: &realmhound_core::assets::DungeonPortalMap,
        indices: &[usize],
        navigate_to: &mut Option<String>,
        col_width: f32,
    ) {
        const MAX_INLINE: usize = MAX_INLINE_COLLECTION_ITEMS;
        let icon_size = 20.0;
        let header_style = RichText::new("DUNGEONS")
            .strong()
            .size(16.0)
            .color(Color32::from_rgb(150, 200, 255));
        // The true right edge of this column, used to measure exactly how
        // much room the icon row has at draw time (`col_left + col_width`)
        // instead of guessing via a fixed per-column overhead estimate.
        let col_right = ui.cursor().left() + col_width;

        let compact = self.compact_view;
        let num_grid_cols = if compact { 5 } else { 6 };

        egui::Grid::new(format!(
            "dungeon_list_col_{}",
            indices.first().copied().unwrap_or(0)
        ))
        .num_columns(num_grid_cols)
        .spacing([8.0, 2.0])
        .show(ui, |ui| {
            // Header row
            ui.label("");
            if !compact {
                ui.label(header_style);
            }
            ui.label(
                RichText::new("Comp.")
                    .strong()
                    .size(12.0)
                    .color(Color32::from_rgb(150, 200, 255)),
            );
            let (grave_rect, _) =
                ui.allocate_exact_size(egui::vec2(icon_size, icon_size), egui::Sense::hover());
            ctx.sprite_renderer
                .draw_sprite_in_rect(ui, GRAVESTONE_ID, grave_rect);
            ui.label(
                RichText::new("%")
                    .strong()
                    .size(12.0)
                    .color(Color32::from_rgb(150, 200, 255)),
            );
            ui.label(
                RichText::new("Collection")
                    .strong()
                    .size(12.0)
                    .color(Color32::from_rgb(150, 200, 255)),
            );
            ui.end_row();

            for &idx in indices {
                let row = &self.index_rows[idx];
                let color = if row.total_items > 0 || row.completions > 0 {
                    Color32::WHITE
                } else {
                    Color32::from_rgb(80, 80, 80)
                };

                let portal_id = portal_map.get_portal_id(&row.name);

                // Icon
                let (sprite_rect, sprite_resp) =
                    ui.allocate_exact_size(egui::vec2(icon_size, icon_size), egui::Sense::hover());
                if let Some(id) = portal_id {
                    ctx.sprite_renderer
                        .draw_outlined_sprite_in_rect(ui, id, sprite_rect);
                }
                attach_dungeon_tooltip(sprite_resp, ctx.sprite_renderer, &row.name, &row.name);

                // Name
                if !compact {
                    let name_resp = ui.label(RichText::new(&row.name).color(color));
                    attach_dungeon_tooltip(name_resp, ctx.sprite_renderer, &row.name, &row.name);
                }

                // Completions
                if row.completions > 0 {
                    ui.label(RichText::new(format!("{}", row.completions)).color(color));
                } else {
                    ui.label(RichText::new("-").color(Color32::from_rgb(80, 80, 80)));
                }

                // Difficulty
                if let Some(diff) = row.difficulty {
                    let diff_color = if row.total_items > 0 || row.completions > 0 {
                        Color32::LIGHT_GRAY
                    } else {
                        Color32::from_rgb(80, 80, 80)
                    };
                    ui.label(RichText::new(format_difficulty(diff)).color(diff_color));
                } else {
                    ui.label(RichText::new("?").color(Color32::from_rgb(80, 80, 80)));
                }

                // Capture right edge before collection columns for click rect
                let click_right = ui.cursor().left();

                // Collection % and item sprites
                if let Some(collection) = self.collections.get(&row.name) {
                    let total = collection.items.len();
                    // % and counts always reflect the full (unfiltered)
                    // collection so applying a display filter doesn't
                    // change completion progress, only which icons show.
                    let obtained_count = {
                        realmhound_core::prof_scope!("dstats_pct");
                        collection
                            .items
                            .iter()
                            .filter(|item| self.obtained_items.contains(&item.item_id))
                            .count()
                    };
                    let pct = if total > 0 {
                        (obtained_count * 100) / total
                    } else {
                        0
                    };
                    let pct_color = if pct == 100 {
                        Color32::from_rgb(100, 255, 100)
                    } else if pct > 0 {
                        Color32::from_rgb(200, 200, 100)
                    } else {
                        Color32::from_rgb(80, 80, 80)
                    };
                    if total > 0 {
                        ui.label(RichText::new(format!("{pct}%")).size(11.0).color(pct_color));
                    } else {
                        ui.label(
                            RichText::new("-")
                                .size(11.0)
                                .color(Color32::from_rgb(80, 80, 80)),
                        );
                    }

                    if collection.is_sectioned() || total > MAX_INLINE {
                        // Collapsible dungeon: show toggle arrow
                        let expanded = self.expanded_collections.contains(&row.name);
                        let arrow = if expanded { "▼" } else { "▶" };
                        let toggle_text = format!("{arrow} {obtained_count}/{total}");
                        let btn = ui.small_button(&toggle_text);
                        if btn.clicked() {
                            if expanded {
                                self.expanded_collections.remove(&row.name);
                            } else {
                                self.expanded_collections.insert(row.name.clone());
                            }
                        }
                    } else {
                        // Regular dungeon: render inline sprites
                        let item_size = 16.0;
                        let spacing = 1.0;
                        let visible = self.visible_items_refs(&collection.items);
                        self.draw_collection_items_row(
                            ui, ctx, &visible, item_size, spacing, col_right,
                        );
                    }
                } else {
                    ui.label("");
                    ui.label("");
                }

                ui.end_row();

                // Expanded view for collapsible dungeons
                if let Some(collection) = self.collections.get(&row.name) {
                    if self.expanded_collections.contains(&row.name) {
                        let item_size = 16.0;
                        let spacing = 1.0;

                        if let Some(sections) = &collection.sections {
                            // Sectioned: show boss groups
                            for section in sections {
                                let visible_section = self.visible_items_refs(&section.items);
                                ui.label("");
                                if !compact {
                                    let section_obtained = section
                                        .items
                                        .iter()
                                        .filter(|i| self.obtained_items.contains(&i.item_id))
                                        .count();
                                    ui.label(
                                        RichText::new(format!(
                                            "  {} ({}/{})",
                                            section.name,
                                            section_obtained,
                                            section.items.len()
                                        ))
                                        .size(11.0)
                                        .color(Color32::from_rgb(180, 180, 220)),
                                    );
                                }
                                ui.label("");
                                ui.label("");
                                ui.label("");
                                self.draw_collection_items_row(
                                    ui,
                                    ctx,
                                    &visible_section,
                                    item_size,
                                    spacing,
                                    col_right,
                                );
                                ui.end_row();
                            }
                        } else {
                            // Non-sectioned: show all items in one expanded row
                            ui.label("");
                            if !compact {
                                ui.label("");
                            }
                            ui.label("");
                            ui.label("");
                            ui.label("");
                            let visible_all = self.visible_items_refs(&collection.items);
                            self.draw_collection_items_row(
                                ui,
                                ctx,
                                &visible_all,
                                item_size,
                                spacing,
                                col_right,
                            );
                            ui.end_row();
                        }
                    }
                }

                // Handle row click via hover highlight on last row rect
                let resp = ui.interact(
                    egui::Rect::from_min_max(
                        egui::pos2(sprite_rect.left(), sprite_rect.top()),
                        egui::pos2(click_right, sprite_rect.bottom()),
                    ),
                    ui.id().with(("row_click", &row.name)),
                    egui::Sense::click(),
                );
                if resp.hovered() {
                    ui.painter().rect_filled(
                        egui::Rect::from_min_max(
                            egui::pos2(sprite_rect.left(), sprite_rect.top()),
                            egui::pos2(click_right, sprite_rect.bottom()),
                        ),
                        2.0,
                        Color32::from_white_alpha(15),
                    );
                }
                if resp.clicked() {
                    *navigate_to = Some(row.name.clone());
                }
                // The row-wide click rect is drawn on top of the icon and
                // name, so attach the drop tooltip here too -- otherwise the
                // occluded icon/name responses never register as hovered.
                attach_dungeon_tooltip(resp, ctx.sprite_renderer, &row.name, &row.name);
            }
        });
    }

    fn render_icon_view(&mut self, ui: &mut egui::Ui, ctx: &mut PanelContext) {
        let portal_map = get_dungeon_portal_map();
        let filtered_indices = self.visible_indices();

        // Keyboard navigation. The first visible tile is selected as soon as the
        // icon view is shown; the arrow keys cycle through the tiles (wrapping at
        // both ends) and Enter opens the selected one. The handling itself lives
        // inside the scroll area because Up/Down need the resolved column count.
        // Anything that owns the keyboard - the search box - suspends this.
        let visible_names: Vec<String> = filtered_indices
            .iter()
            .map(|&i| self.index_rows[i].name.clone())
            .collect();
        let selection_missing = !self
            .selected_icon
            .as_ref()
            .is_some_and(|sel| visible_names.contains(sel));
        if visible_names.is_empty() {
            self.selected_icon = None;
        } else if selection_missing {
            self.selected_icon = Some(visible_names[0].clone());
        }
        // Completion per visible row, computed here so the grid closure below
        // doesn't have to reach into the collections map (which would clash with
        // the mutation that follows a click).
        let completion_by_row: HashMap<String, u32> = filtered_indices
            .iter()
            .filter_map(|&i| {
                let name = self.index_rows[i].name.clone();
                self.collections
                    .get(&name)
                    .and_then(|c| {
                        let total = c.items.len();
                        (total > 0).then(|| {
                            let obtained = c
                                .items
                                .iter()
                                .filter(|it| self.obtained_items.contains(&it.item_id))
                                .count();
                            ((obtained * 100) / total) as u32
                        })
                    })
                    .map(|pct| (name, pct))
            })
            .collect();

        ScrollArea::vertical().auto_shrink(false).show(ui, |ui| {
            let mut navigate_to: Option<String> = None;

            let available_width = ui.available_width();
            let button_width = 150.0;
            let cols = (available_width / button_width).floor().max(1.0) as usize;

            if !visible_names.is_empty() && ui.memory(|m| m.focused().is_none()) {
                let (left, right, up, down, enter) = ui.input(|i| {
                    (
                        i.key_pressed(egui::Key::ArrowLeft),
                        i.key_pressed(egui::Key::ArrowRight),
                        i.key_pressed(egui::Key::ArrowUp),
                        i.key_pressed(egui::Key::ArrowDown),
                        i.key_pressed(egui::Key::Enter),
                    )
                });
                if let Some(sel) = self.selected_icon.clone() {
                    if let Some(pos) = visible_names.iter().position(|n| *n == sel) {
                        let dir = if left {
                            Some(IconNav::Left)
                        } else if right {
                            Some(IconNav::Right)
                        } else if up {
                            Some(IconNav::Up)
                        } else if down {
                            Some(IconNav::Down)
                        } else {
                            None
                        };
                        if let Some(next) =
                            dir.and_then(|dir| icon_nav_target(pos, visible_names.len(), cols, dir))
                        {
                            self.selected_icon = Some(visible_names[next].clone());
                        }
                        if enter {
                            if let Some(row) = self.index_rows.iter().find(|r| r.name == sel) {
                                navigate_to = Some(row.name.clone());
                            }
                        }
                    }
                }
            }

            egui::Grid::new("dungeon_icon_grid")
                .num_columns(cols)
                .spacing(egui::vec2(12.0, 12.0))
                .show(ui, |ui| {
                    for (i, &idx) in filtered_indices.iter().enumerate() {
                        if i > 0 && i % cols == 0 {
                            ui.end_row();
                        }
                        let row = &self.index_rows[idx];

                        let portal_id = portal_map.get_portal_id(&row.name);
                        let tile_width = button_width - 12.0;
                        let tile_height = 120.0;

                        let (rect, resp) = ui.allocate_exact_size(
                            egui::vec2(tile_width, tile_height),
                            egui::Sense::click(),
                        );

                        if resp.clicked() {
                            navigate_to = Some(row.name.clone());
                        }
                        attach_dungeon_tooltip(
                            resp.clone(),
                            ctx.sprite_renderer,
                            &row.name,
                            &row.name,
                        );

                        if ui.is_rect_visible(rect) {
                            let painter = ui.painter();
                            let is_selected =
                                self.selected_icon.as_deref() == Some(row.name.as_str());

                            let bg_color = if is_selected {
                                // Selected tile: tinted with the navigation blue.
                                Color32::from_rgba_unmultiplied(0x04, 0x97, 0xff, 70)
                            } else if resp.hovered() {
                                Color32::from_white_alpha(25)
                            } else {
                                Color32::from_white_alpha(10)
                            };
                            painter.rect_filled(rect, 4.0, bg_color);

                            if is_selected {
                                painter.rect_stroke(
                                    rect,
                                    4.0,
                                    egui::Stroke::new(1.5_f32, Color32::from_rgb(0x04, 0x97, 0xff)),
                                    egui::StrokeKind::Inside,
                                );
                            }

                            // Collection completion in the top-left corner, and a
                            // golden frame once nothing is missing from it.
                            if let Some(pct) = completion_by_row.get(&row.name).copied() {
                                let pct_color = if pct == 100 {
                                    Color32::from_rgb(100, 255, 100)
                                } else if pct > 0 {
                                    Color32::from_rgb(200, 200, 100)
                                } else {
                                    Color32::from_rgb(120, 120, 120)
                                };
                                painter.text(
                                    egui::pos2(rect.left() + 4.0, rect.top() + 4.0),
                                    egui::Align2::LEFT_TOP,
                                    format!("{pct}%"),
                                    egui::FontId::proportional(10.0),
                                    pct_color,
                                );
                                if pct == 100 {
                                    painter.rect_stroke(
                                        rect,
                                        4.0,
                                        egui::Stroke::new(
                                            2.0_f32,
                                            Color32::from_rgb(0xff, 0xbf, 0x00),
                                        ),
                                        egui::StrokeKind::Inside,
                                    );
                                }
                            }

                            // Portal sprite (centered vertically in upper portion)
                            let sprite_size = 40.0;
                            let sprite_rect = egui::Rect::from_center_size(
                                egui::pos2(rect.center().x, rect.top() + 38.0),
                                egui::vec2(sprite_size, sprite_size),
                            );
                            if let Some(id) = portal_id {
                                ctx.sprite_renderer.draw_outlined_sprite_in_rect(
                                    ui,
                                    id,
                                    sprite_rect,
                                );
                            } else {
                                painter.text(
                                    sprite_rect.center(),
                                    egui::Align2::CENTER_CENTER,
                                    "◆",
                                    egui::FontId::proportional(20.0),
                                    Color32::GRAY,
                                );
                            }

                            // Completions (top-right corner)
                            if row.completions > 0 {
                                let comp_text = format!("{}", row.completions);
                                let comp_font = egui::FontId::proportional(10.0);
                                painter.text(
                                    egui::pos2(rect.right() - 4.0, rect.top() + 4.0),
                                    egui::Align2::RIGHT_TOP,
                                    &comp_text,
                                    comp_font,
                                    Color32::from_rgb(180, 220, 255),
                                );
                            }

                            // Dungeon name - wrap and center each line independently
                            let name_font = egui::FontId::proportional(12.5);
                            let wrap_width = tile_width - 8.0;
                            let name_top = rect.top() + 62.0;

                            // First layout to get line breaks
                            let name_galley = painter.layout(
                                row.name.clone(),
                                name_font.clone(),
                                Color32::WHITE,
                                wrap_width,
                            );
                            let name_height = name_galley.size().y;
                            let line_height = if name_galley.rows.len() > 1 {
                                name_galley.rows[0].height()
                            } else {
                                name_height
                            };

                            // Render each row centered
                            for (line_idx, row_info) in name_galley.rows.iter().enumerate() {
                                let line_text: String =
                                    row_info.glyphs.iter().map(|g| g.chr).collect();
                                let line_text = line_text.trim().to_string();
                                if line_text.is_empty() {
                                    continue;
                                }
                                let y = name_top + line_idx as f32 * line_height;
                                painter.text(
                                    egui::pos2(rect.center().x, y),
                                    egui::Align2::CENTER_TOP,
                                    &line_text,
                                    name_font.clone(),
                                    Color32::WHITE,
                                );
                            }

                            // Difficulty: N [gravestone] - always below 2 lines of name space
                            if let Some(diff) = row.difficulty {
                                let diff_text = format!("Difficulty: {}", format_difficulty(diff));
                                let diff_font = egui::FontId::proportional(10.0);
                                let text_galley = painter.layout_no_wrap(
                                    diff_text.clone(),
                                    diff_font.clone(),
                                    Color32::LIGHT_GRAY,
                                );
                                let grave_size = 12.0;
                                let total_w = text_galley.size().x + 4.0 + grave_size;
                                let left_x = rect.center().x - total_w / 2.0;
                                let two_line_height = line_height * 2.0;
                                let diff_y = name_top + two_line_height + 2.0;

                                painter.text(
                                    egui::pos2(left_x, diff_y),
                                    egui::Align2::LEFT_TOP,
                                    &diff_text,
                                    diff_font,
                                    Color32::LIGHT_GRAY,
                                );

                                let grave_rect = egui::Rect::from_center_size(
                                    egui::pos2(
                                        left_x + text_galley.size().x + 4.0 + grave_size / 2.0,
                                        diff_y + text_galley.size().y / 2.0,
                                    ),
                                    egui::vec2(grave_size, grave_size),
                                );
                                ctx.sprite_renderer.draw_sprite_in_rect(
                                    ui,
                                    GRAVESTONE_ID,
                                    grave_rect,
                                );
                            }
                        }
                    }
                });

            if let Some(display_name) = navigate_to {
                self.selected_icon = Some(display_name.clone());
                let (db_names, rs_keys) = self.row_source_keys(&display_name);
                self.detail_slot.cancel();
                self.detail_loading_dungeon = None;
                self.detail_retry_at = None;
                self.page = Page::Detail {
                    name: display_name.clone(),
                };
                self.schedule_load_detail(
                    &db_names,
                    &rs_keys,
                    ctx.loot_database,
                    &display_name,
                    ui.ctx(),
                );
            }
        });
    }

    fn render_detail(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &mut PanelContext,
        dungeon: &str,
    ) -> Vec<AppAction> {
        let mut actions = Vec::new();

        // Lazily reload detail cache if cleared by refresh
        if self.detail_cache.is_none() {
            let (db_names, rs_keys) = self.row_source_keys(dungeon);
            self.schedule_load_detail(&db_names, &rs_keys, ctx.loot_database, dungeon, ui.ctx());
        }

        let shadcn = ctx.shadcn;

        // Backspace is the keyboard twin of "← Back", taking the dungeon page
        // back to the list (whichever view mode it was opened from).
        if ui.memory(|m| m.focused().is_none()) && ui.input(|i| i.key_pressed(egui::Key::Backspace))
        {
            self.page = Page::Index;
            self.detail_slot.cancel();
            self.detail_loading_dungeon = None;
            self.detail_retry_at = None;
            self.detail_cache = None;
            return actions;
        }

        // Navigation band, matching the other panels' navigation rows (darker
        // secondary fill). Back sits first, as it does in those panels, followed
        // by Previous/Next walking the same filtered list the dungeon was opened
        // from; the filters trail behind them. The dungeon's own details belong
        // in the page header below.
        let (prev, next) = self.detail_neighbours(dungeon);
        let mut open: Option<(String, Vec<String>)> = None;
        shadcn.header_band(ui, shadcn.secondary_header_fill(), |ui| {
            shadcn.band_row(ui, |ui| {
                if shadcn.btn(ui, "← Back").clicked() {
                    self.page = Page::Index;
                    self.detail_slot.cancel();
                    self.detail_loading_dungeon = None;
                    self.detail_retry_at = None;
                    self.detail_cache = None;
                }
                if ui
                    .add_enabled(prev.is_some(), egui::Button::new("<< Previous"))
                    .clicked()
                {
                    open = prev.clone();
                }
                if ui
                    .add_enabled(next.is_some(), egui::Button::new("Next >>"))
                    .clicked()
                {
                    open = next.clone();
                }
                ui.separator();
                if self.render_filter_group(ui, shadcn, &mut ctx.sprite_renderer) {
                    actions.push(AppAction::SaveTrophyHallView);
                }
                ui.separator();
                crate::image_clip::clip_button_labeled(
                    ui,
                    crate::image_clip::ClipTarget::TrophyDungeon {
                        dungeon: dungeon.to_string(),
                    },
                    ctx.image_clip,
                );
            });
        });

        // Swapping to a neighbour needs the new row's source keys, so it happens
        // here rather than inside the band closure. Returning early avoids
        // drawing this frame's header for the old dungeon while the body already
        // belongs to the new one.
        if let Some((name, _)) = open {
            self.selected_icon = Some(name.clone());
            let (db_names, rs_keys) = self.row_source_keys(&name);
            self.detail_slot.cancel();
            self.detail_loading_dungeon = None;
            self.detail_retry_at = None;
            self.page = Page::Detail { name: name.clone() };
            self.schedule_load_detail(&db_names, &rs_keys, ctx.loot_database, &name, ui.ctx());
            return actions;
        }

        self.render_detail_header(ui, ctx, dungeon);

        self.render_detail_body(ui, ctx, dungeon);

        actions
    }

    /// Dungeon page header: portal, name, difficulty, completion, runs and
    /// time spent. Kept above the Collection section.
    fn render_detail_header(
        &self,
        ui: &mut egui::Ui,
        ctx: &mut PanelContext,
        dungeon: &str,
    ) -> f32 {
        let shadcn = ctx.shadcn;
        shadcn.header_band_page(ui, shadcn.colors().background, |ui| {
            shadcn.band_row(ui, |ui| {
                let portal_map = get_dungeon_portal_map();
                let portal_id = portal_map.get_portal_id(dungeon);
                let portal_resp =
                    render_portal_sprite_sized(ui, portal_id, ctx.sprite_renderer, 32.0);
                attach_dungeon_tooltip(portal_resp, ctx.sprite_renderer, dungeon, dungeon);

                let name_resp = ui.heading(dungeon);
                attach_dungeon_tooltip(name_resp, ctx.sprite_renderer, dungeon, dungeon);

                let sep_color = Color32::from_rgb(150, 150, 150);

                if let Some(diff) = dungeon_difficulty(dungeon) {
                    ui.label(RichText::new("•").size(15.0).strong().color(sep_color));
                    ui.label(
                        RichText::new(format!("Difficulty: {}", format_difficulty(diff)))
                            .color(Color32::LIGHT_GRAY),
                    );
                    let (grave_rect, _) =
                        ui.allocate_exact_size(egui::vec2(16.0, 16.0), egui::Sense::hover());
                    ctx.sprite_renderer
                        .draw_sprite_in_rect(ui, GRAVESTONE_ID, grave_rect);
                }

                // Completion %: obtained/total of the full (unfiltered) collection.
                if let Some(collection) = self.collections.get(dungeon) {
                    let total = collection.items.len();
                    if total > 0 {
                        let obtained = collection
                            .items
                            .iter()
                            .filter(|i| self.obtained_items.contains(&i.item_id))
                            .count();
                        let pct = (obtained * 100) / total;
                        let pct_color = if pct == 100 {
                            Color32::from_rgb(100, 255, 100)
                        } else if pct > 0 {
                            Color32::from_rgb(200, 200, 100)
                        } else {
                            Color32::from_rgb(80, 80, 80)
                        };
                        ui.label(RichText::new("•").size(15.0).strong().color(sep_color));
                        ui.label(RichText::new(format!("{pct}%")).color(pct_color));
                    }
                }

                // Runs: total completions across all characters. Realm and the Vault
                // are not completed runs, so they never show a counter (it would
                // always read "0 runs").
                let completions = self
                    .index_rows
                    .iter()
                    .find(|r| r.name == dungeon)
                    .map(|r| r.completions)
                    .unwrap_or(0);
                if runs_apply_to(dungeon) {
                    ui.label(RichText::new("•").size(15.0).strong().color(sep_color));
                    let runs_label = if completions == 1 {
                        "1 run".to_string()
                    } else {
                        format!("{completions} runs")
                    };
                    ui.label(RichText::new(runs_label).color(Color32::LIGHT_GRAY));
                }

                // Time spent: running per-dungeon counter (RealmHound and/or
                // RealmShark, per the Data Source selector). Hidden when unknown.
                let time_ms = self
                    .index_rows
                    .iter()
                    .find(|r| r.name == dungeon)
                    .map(|r| r.time_ms)
                    .unwrap_or(0);
                if time_ms > 0 {
                    ui.label(RichText::new("•").size(15.0).strong().color(sep_color));
                    ui.label(
                        RichText::new(format!("Time spent: {}", format_dungeon_time(time_ms)))
                            .color(Color32::LIGHT_GRAY),
                    );
                }
                ui.min_rect().right()
            })
        })
    }

    /// Enlarged collection grid shown at the top of the dungeon detail page.
    fn render_detail_collection(
        &self,
        ui: &mut egui::Ui,
        ctx: &mut PanelContext,
        dungeon: &str,
    ) -> f32 {
        let Some(collection) = self.collections.get(dungeon) else {
            return 0.0;
        };
        let mut content_right = 0.0_f32;

        let item_size = 38.0;
        let spacing = 3.0;
        // Counts always reflect the full (unfiltered) collection so applying
        // a display filter doesn't change completion progress.
        let total = collection.items.len();
        let obtained_count = collection
            .items
            .iter()
            .filter(|i| self.obtained_items.contains(&i.item_id))
            .count();

        let heading = ui.horizontal(|ui| {
            ui.heading("Collection");
            ui.label(
                RichText::new(format!("({obtained_count}/{total})")).color(Color32::LIGHT_GRAY),
            );
        });
        content_right = content_right.max(heading.response.rect.right());
        ui.add_space(6.0);

        if let Some(sections) = &collection.sections {
            for section in sections {
                let sec_obtained = section
                    .items
                    .iter()
                    .filter(|i| self.obtained_items.contains(&i.item_id))
                    .count();
                let mut section_right = 0.0_f32;
                egui::CollapsingHeader::new(
                    RichText::new(format!(
                        "{} ({}/{})",
                        section.name,
                        sec_obtained,
                        section.items.len()
                    ))
                    .strong()
                    .color(Color32::from_rgb(180, 180, 220)),
                )
                .id_salt((dungeon, &section.name))
                .default_open(true)
                .show(ui, |ui| {
                    let row = ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing = egui::vec2(spacing, spacing);
                        for item in section.items.iter().filter(|i| self.group_visible(i.group)) {
                            self.draw_collection_item_icon(
                                ui,
                                ctx,
                                item.item_id,
                                &item.name,
                                item_size,
                                true,
                            );
                        }
                    });
                    section_right = row.response.rect.right();
                });
                content_right = content_right.max(section_right);
                ui.add_space(6.0);
            }
        } else {
            let row = ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = egui::vec2(spacing, spacing);
                for item in collection
                    .items
                    .iter()
                    .filter(|i| self.group_visible(i.group))
                {
                    self.draw_collection_item_icon(
                        ui,
                        ctx,
                        item.item_id,
                        &item.name,
                        item_size,
                        true,
                    );
                }
            });
            content_right = content_right.max(row.response.rect.right());
        }

        ui.add_space(8.0);
        ui.separator();
        ui.add_space(4.0);
        content_right
    }

    /// Draws collection item icons, wrapping onto up to `MAX_ITEM_ROW_LINES`
    /// lines to use available vertical space before falling back to a "+N"
    /// truncation indicator (hover shows the hidden item names). Capping the
    /// line count (rather than wrapping unbounded) keeps the index list's
    /// column-balancing estimate (`estimated_row_weight`) reasonably accurate;
    /// unbounded wrapping previously let one row grow far taller than
    /// estimated, causing columns to overlap/misalign after a resize.
    const MAX_ITEM_ROW_LINES: usize = 2;

    /// Whether items of `group` should currently be shown, per the top-bar
    /// ST/UT/Shiny filters. Upgrade materials are never hidden by these
    /// filters since they aren't ST/UT/Shiny items.
    fn group_visible(&self, group: ItemGroup) -> bool {
        match group {
            ItemGroup::ShinyUt => self.show_shiny,
            ItemGroup::Ut => self.show_ut,
            ItemGroup::St => self.show_st,
            ItemGroup::Upgrade => true,
        }
    }

    /// Count of `items` currently visible under the ST/UT/Shiny filters.
    fn visible_item_count(&self, items: &[CollectionItem]) -> usize {
        items.iter().filter(|i| self.group_visible(i.group)).count()
    }

    /// Borrowed references to the subset of `items` currently visible under
    /// the ST/UT/Shiny filters (avoids cloning `CollectionItem` strings).
    fn visible_items_refs<'a>(&self, items: &'a [CollectionItem]) -> Vec<&'a CollectionItem> {
        items
            .iter()
            .filter(|i| self.group_visible(i.group))
            .collect()
    }

    fn draw_collection_items_row(
        &self,
        ui: &mut egui::Ui,
        ctx: &mut PanelContext,
        items: &[&CollectionItem],
        item_size: f32,
        spacing: f32,
        col_right: f32,
    ) {
        // Measured directly from the known right edge of this column rather
        // than `ui.available_width()`: egui's `Grid` reports the last
        // column's available width using frame-lagged/heuristic logic (see
        // `GridLayout::available_rect`), which was unreliable here and let
        // long icon rows silently skip wrapping or overflow past the edge.
        let available = (col_right - ui.cursor().left()).max(item_size);
        let slot_width = item_size + spacing;
        let per_line = ((available / slot_width).floor() as usize).max(1);
        let capacity = per_line * Self::MAX_ITEM_ROW_LINES;

        ui.vertical(|ui| {
            ui.spacing_mut().item_spacing.y = 1.0;
            if items.len() <= capacity {
                for chunk in items.chunks(per_line) {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = spacing;
                        for item in chunk {
                            self.draw_collection_item_icon(
                                ui,
                                ctx,
                                item.item_id,
                                &item.name,
                                item_size,
                                false,
                            );
                        }
                    });
                }
            } else {
                let full_lines = Self::MAX_ITEM_ROW_LINES.saturating_sub(1);
                for chunk in items[..full_lines * per_line].chunks(per_line) {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = spacing;
                        for item in chunk {
                            self.draw_collection_item_icon(
                                ui,
                                ctx,
                                item.item_id,
                                &item.name,
                                item_size,
                                false,
                            );
                        }
                    });
                }
                let remaining = &items[full_lines * per_line..];
                // Reserve one slot's worth of width for the "+N" label.
                let shown = per_line.saturating_sub(1).max(1).min(remaining.len());
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = spacing;
                    for item in &remaining[..shown] {
                        self.draw_collection_item_icon(
                            ui,
                            ctx,
                            item.item_id,
                            &item.name,
                            item_size,
                            false,
                        );
                    }
                    let hidden = remaining.len() - shown;
                    let more_resp = ui.label(
                        RichText::new(format!("+{hidden}"))
                            .size(10.0)
                            .color(Color32::from_rgb(150, 150, 150)),
                    );
                    if more_resp.wants_hover_tip() {
                        more_resp.hover_tip(
                            remaining[shown..]
                                .iter()
                                .map(|i| i.name.as_str())
                                .collect::<Vec<_>>()
                                .join(", "),
                        );
                    }
                });
            }
        });
    }

    fn draw_collection_item_icon(
        &self,
        ui: &mut egui::Ui,
        ctx: &mut PanelContext,
        item_id: i32,
        item_name: &str,
        item_size: f32,
        detail: bool,
    ) {
        let obtained = self.obtained_items.contains(&item_id);
        let (item_rect, resp) =
            ui.allocate_exact_size(egui::vec2(item_size, item_size), egui::Sense::hover());
        if detail {
            // Match the "All Items" loot tiles: native-frame art inset inside a
            // padded slot (frameless here) so overlays like the shiny sparkle
            // have top/left margin and aren't clipped.
            let art_rect = item_rect.shrink(item_size * 3.0 / 38.0);
            if obtained {
                ctx.sprite_renderer
                    .draw_outlined_sprite_in_rect_native(ui, item_id, art_rect);
            } else {
                ctx.sprite_renderer
                    .draw_outlined_sprite_in_rect_native_tinted(
                        ui,
                        item_id,
                        art_rect,
                        Color32::from_rgb(30, 30, 30),
                    );
            }
            if ctx.sprite_renderer.is_shiny(item_id) {
                // Darken the sparkle for unobtained items so it only lights up
                // once the item is discovered.
                let sparkle_tint = if obtained {
                    Color32::WHITE
                } else {
                    Color32::from_rgb(30, 30, 30)
                };
                ctx.sprite_renderer
                    .draw_shiny_overlay_in_rect(ui, item_rect, sparkle_tint);
            }
            // Discovered items show their highest discovered rarity as a gem.
            // Undiscovered items and Common (no slot) rarities stay unslotted.
            if self.show_item_rarities && obtained && !has_no_enchant_slots(item_id) {
                if let Some(slots) = self.highest_discovered_rarity(item_id) {
                    let gem_size = item_size * 0.45;
                    let gem_rect = egui::Rect::from_min_size(
                        egui::pos2(item_rect.right() - gem_size, item_rect.bottom() - gem_size),
                        egui::vec2(gem_size, gem_size),
                    );
                    ctx.sprite_renderer.draw_enchant_tier_in_rect_scaled(
                        ui,
                        (slots - 1) as usize,
                        gem_rect,
                    );
                }
            }
        } else {
            // Index list: tight, sparkle-free icons filling the cell.
            if obtained {
                ctx.sprite_renderer
                    .draw_outlined_sprite_in_rect(ui, item_id, item_rect);
            } else {
                ctx.sprite_renderer.draw_outlined_sprite_in_rect_tinted(
                    ui,
                    item_id,
                    item_rect,
                    Color32::from_rgb(30, 30, 30),
                );
            }
        }
        if resp.wants_hover_tip() {
            let seen = self.rarity_seen.get(&item_id);
            let possible: &[u8] = if has_no_enchant_slots(item_id) {
                &[]
            } else {
                restricted_rarities(item_id).unwrap_or(&[0, 1, 2, 3, 4])
            };
            let rarities: Vec<(u8, &str, bool)> = possible
                .iter()
                .map(|&slots| {
                    (
                        slots,
                        rarity_name(slots),
                        seen.map(|s| s.contains(&slots)).unwrap_or(false),
                    )
                })
                .collect();
            ctx.sprite_renderer
                .show_item_tooltip_with_rarities(ui, &resp, item_id, item_name, &rarities);
        }
    }

    /// Highest non-Common enchant-slot count ever discovered for `item_id`.
    ///
    /// `None` when nothing above Common has been recorded, so undiscovered
    /// items and Common-only items stay unslotted. `rarity_seen` merges
    /// tracked drop history with currently-owned instances.
    fn highest_discovered_rarity(&self, item_id: i32) -> Option<u8> {
        self.rarity_seen
            .get(&item_id)
            .and_then(|seen| seen.iter().copied().filter(|&slots| slots > 0).max())
            .map(|slots| slots.min(4))
    }

    /// Tracked-loot breakdown (per-item drop counts + mob-item table), sourced
    /// via the Data Source selector, shown below the collection on the detail page.
    fn render_detail_body(&mut self, ui: &mut egui::Ui, ctx: &mut PanelContext, dungeon: &str) {
        // Salted per dungeon so Previous/Next open the neighbour at the top
        // instead of inheriting the previous dungeon's scroll position.
        let scroll_out = ScrollArea::vertical()
            .auto_shrink(false)
            .id_salt(("dungeon_detail", dungeon))
            .show(ui, |ui| {
                self.render_detail_collection(ui, ctx, dungeon);

                let Some(detail) = &self.detail_cache else {
                    ui.label("No tracked loot drops recorded.");
                    return;
                };

                if detail.items.is_empty() {
                    ui.label("No tracked loot drops recorded.");
                    return;
                }

                ui.heading("All Items");
                ui.add_space(4.0);

                let available_width = ui.available_width();
                let tile_width = 46.0;
                let spacing = 4.0;
                let cols = (available_width / tile_width).floor().max(1.0) as usize;
                let row_height = 62.0; // tile + count label
                let total_rows = (detail.items.len() + cols - 1) / cols;

                // Virtualized grid: allocate full height, render only visible rows
                let (total_rect, _) = ui.allocate_exact_size(
                    egui::vec2(available_width, total_rows as f32 * (row_height + spacing)),
                    egui::Sense::hover(),
                );

                let clip_rect = ui.clip_rect();
                let first_visible_row = ((clip_rect.top() - total_rect.top())
                    / (row_height + spacing))
                    .floor()
                    .max(0.0) as usize;
                let last_visible_row = ((clip_rect.bottom() - total_rect.top())
                    / (row_height + spacing))
                    .ceil()
                    .min(total_rows as f32) as usize;

                for row in first_visible_row..last_visible_row {
                    let row_start = row * cols;
                    let row_end = (row_start + cols).min(detail.items.len());
                    let row_y = total_rect.top() + row as f32 * (row_height + spacing);

                    for (col, item_idx) in (row_start..row_end).enumerate() {
                        let item = &detail.items[item_idx];
                        let tile_x = total_rect.left() + col as f32 * tile_width;
                        let tile_rect = egui::Rect::from_min_size(
                            egui::pos2(tile_x, row_y),
                            egui::vec2(tile_width, row_height),
                        );

                        let mut child_ui = ui.new_child(
                            egui::UiBuilder::new()
                                .max_rect(tile_rect)
                                .layout(egui::Layout::top_down(egui::Align::Center)),
                        );
                        let rarity_counts: Vec<(u8, &str, u32)> = if detail
                            .enchantable
                            .contains(&item.item_id)
                        {
                            detail
                                .rarity_breakdowns
                                .get(&item.item_id)
                                .map(|breakdown| {
                                    breakdown
                                        .iter()
                                        .map(|&(slots, count)| {
                                            (slots as u8, rarity_name(slots as u8), count as u32)
                                        })
                                        .collect()
                                })
                                .unwrap_or_default()
                        } else {
                            Vec::new()
                        };
                        ctx.sprite_renderer.render_item_tile_with_rarity_counts(
                            &mut child_ui,
                            item.item_id,
                            Some(&item.item_name),
                            &rarity_counts,
                        );
                        child_ui.label(
                            RichText::new(format!("×{}", item.total_count))
                                .size(10.0)
                                .color(Color32::LIGHT_GRAY),
                        );
                    }
                }

                if !detail.mob_items.is_empty() {
                    ui.add_space(12.0);
                    ui.heading("Drops By Monster");
                    ui.add_space(4.0);

                    let mut i = 0;
                    while i < detail.mob_items.len() {
                        let mob_name = detail.mob_items[i].mob_name.clone();
                        let mob_type = detail.mob_items[i].mob_type;

                        let start = i;
                        while i < detail.mob_items.len() && detail.mob_items[i].mob_name == mob_name
                        {
                            i += 1;
                        }

                        let header_id =
                            egui::Id::new(format!("mob_section_{}_{}", mob_type, start));
                        egui::collapsing_header::CollapsingState::load_with_default_open(
                            ui.ctx(),
                            header_id,
                            false,
                        )
                        .show_header(ui, |ui| {
                            let sprite_type = realmhound_core::assets::normalize_train_sprite(
                                mob_type, &mob_name,
                            );
                            render_mob_sprite(ui, sprite_type, ctx.sprite_renderer);
                            ui.label(RichText::new(&mob_name).strong());
                        })
                        .body(|ui| {
                            egui::Grid::new(format!("mob_items_{}_{}", mob_type, start))
                                .num_columns(cols)
                                .spacing(egui::vec2(4.0, 4.0))
                                .show(ui, |ui| {
                                    for (j, idx) in (start..i).enumerate() {
                                        if j > 0 && j % cols == 0 {
                                            ui.end_row();
                                        }
                                        let mob_item = &detail.mob_items[idx];
                                        ui.vertical(|ui| {
                                            let rarity_counts: Vec<(u8, &str, u32)> =
                                                if detail.enchantable.contains(&mob_item.item_id) {
                                                    detail
                                                        .rarity_breakdowns
                                                        .get(&mob_item.item_id)
                                                        .map(|breakdown| {
                                                            breakdown
                                                                .iter()
                                                                .map(|&(slots, count)| {
                                                                    (
                                                                        slots as u8,
                                                                        rarity_name(slots as u8),
                                                                        count as u32,
                                                                    )
                                                                })
                                                                .collect()
                                                        })
                                                        .unwrap_or_default()
                                                } else {
                                                    Vec::new()
                                                };
                                            ctx.sprite_renderer
                                                .render_item_tile_with_rarity_counts(
                                                    ui,
                                                    mob_item.item_id,
                                                    Some(&mob_item.item_name),
                                                    &rarity_counts,
                                                );
                                            ui.label(
                                                RichText::new(format!("×{}", mob_item.count))
                                                    .size(10.0)
                                                    .color(Color32::LIGHT_GRAY),
                                            );
                                        });
                                    }
                                });
                        });

                        ui.add_space(4.0);
                    }
                }
            });
        self.clip_viewport = scroll_out.inner_rect.size();
    }

    fn render_clip(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &mut PanelContext,
        dungeon: &str,
        clip: &mut crate::image_clip::ClipRenderState,
    ) {
        let wanted = if self.clip_viewport.x > 0.0 && self.clip_viewport.y > 0.0 {
            self.clip_viewport
        } else {
            ui.available_size()
        };
        let mut report = clip.report;
        let mut measured_width = None;
        crate::image_clip::show_clip_scroll_area(
            ui,
            &mut report,
            wanted,
            clip.offset,
            false,
            |ui| {
                let left = ui.max_rect().left();
                let header_right = self.render_detail_header(ui, ctx, dungeon);
                let collection_right = self.render_detail_collection(ui, ctx, dungeon);
                measured_width = Some((header_right.max(collection_right) - left).max(1.0));
            },
        );
        report.content_width = measured_width;
        clip.report = report;
    }
}

// ---------------------------------------------------------------------------
// Panel trait
// ---------------------------------------------------------------------------

impl Panel for TrophyHallPanel {
    fn show(&mut self, ui: &mut egui::Ui, ctx: &mut PanelContext) -> Vec<AppAction> {
        self.poll_background_tasks(ctx.account_data, ui.ctx());
        self.schedule_refresh_if_stale(
            ctx.loot_database,
            ctx.account_data,
            ctx.account_epoch,
            ctx.combat_database,
            ctx.data_revs,
            ui.ctx(),
        );

        if let Some(mut clip) = ctx.clip.take() {
            match clip.target.clone() {
                crate::image_clip::ClipTarget::TrophyIndex => {
                    if matches!(self.page, Page::Index) {
                        self.sort_index();
                        self.render_list_view_with_clip(ui, ctx, Some(&mut clip));
                    }
                }
                crate::image_clip::ClipTarget::TrophyDungeon { dungeon } => {
                    if let Page::Detail { name } = &self.page {
                        if name == &dungeon {
                            self.render_clip(ui, ctx, &dungeon, &mut clip);
                        }
                    }
                }
                _ => {}
            }
            ctx.clip = Some(clip);
            return Vec::new();
        }

        match self.page.clone() {
            Page::Index => self.render_index(ui, ctx),
            Page::Detail { name } => self.render_detail(ui, ctx, &name),
        }
    }
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn format_difficulty(diff: f32) -> String {
    if diff.fract() == 0.0 {
        format!("{}", diff as i32)
    } else {
        format!("{:.1}", diff)
    }
}

/// Human-readable dungeon time (e.g. "3h 12m", "8m 5s", "42s").
fn format_dungeon_time(ms: u64) -> String {
    let total_secs = ms / 1000;
    let hours = total_secs / 3600;
    let mins = (total_secs % 3600) / 60;
    let secs = total_secs % 60;
    if hours > 0 {
        format!("{hours}h {mins}m")
    } else if mins > 0 {
        format!("{mins}m {secs}s")
    } else {
        format!("{secs}s")
    }
}

const GRAVESTONE_ID: i32 = 1282;
/// Collections above this many items switch from inline sprite rows to a
/// collapsible toggle in the index list (matches render_list_column).
const MAX_INLINE_COLLECTION_ITEMS: usize = 24;

/// Portal sprite for the dungeon page header, drawn with the same outline the
/// index view's tiles use so the two read alike.
fn render_portal_sprite_sized(
    ui: &mut egui::Ui,
    portal_id: Option<i32>,
    sprite_renderer: &mut SpriteRenderer,
    size: f32,
) -> egui::Response {
    let (rect, response) = ui.allocate_exact_size(egui::vec2(size, size), egui::Sense::hover());
    if !ui.is_rect_visible(rect) {
        return response;
    }
    let drawn = if let Some(id) = portal_id {
        sprite_renderer.draw_outlined_sprite_in_rect(ui, id, rect)
    } else {
        false
    };
    if !drawn {
        ui.painter().text(
            rect.center(),
            egui::Align2::CENTER_CENTER,
            "◆",
            egui::FontId::proportional(size * 0.5),
            Color32::GRAY,
        );
    }
    response
}

fn render_mob_sprite(ui: &mut egui::Ui, mob_type: i32, sprite_renderer: &mut SpriteRenderer) {
    let size = 28.0;
    let (rect, _) = ui.allocate_exact_size(egui::vec2(size, size), egui::Sense::hover());
    if !ui.is_rect_visible(rect) {
        return;
    }
    // Skip environmental structures wrongly stored as sources; leave the "?" gap.
    if mob_type > 0 && realmhound_core::assets::get_asset_manager().is_valid_drop_source(mob_type) {
        sprite_renderer.draw_outlined_sprite_in_rect(ui, mob_type, rect);
    }
}

/// Rarity rank for sorting: Shiny UT (4) > UT (3) > ST (2) > Tiered (1) > rest (0).
fn item_rarity_rank(item_id: i32, asset_mgr: &realmhound_core::assets::AssetManager) -> u8 {
    asset_mgr
        .with_object(item_id, |obj| {
            if obj.is_shiny() && obj.is_ut() {
                4
            } else if obj.is_ut() {
                3
            } else if obj.is_st() {
                2
            } else if obj.is_tiered() {
                1
            } else {
                0
            }
        })
        .unwrap_or(0)
}

/// Non-dungeon locations that appear in loot DB but shouldn't be shown as dungeons.
fn is_non_dungeon_location(name: &str) -> bool {
    const EXCLUDED: &[&str] = &["Nexus", "Guild Hall", "{s.nexus}"];
    EXCLUDED.iter().any(|&e| name.eq_ignore_ascii_case(e))
}

/// Whether a "runs" counter means anything for a dungeon row. Realm and the
/// Vault are permanent locations rather than completed runs, so their header
/// omits the counter instead of printing "0 runs".
fn runs_apply_to(dungeon: &str) -> bool {
    !matches!(dungeon, "Realm" | "Vault")
}

/// Whether a dungeon row belongs to the Legacy family: the Time Chamber's retro
/// dungeons and the Legacy Heroic reskins. They are listed by default and can be
/// filtered out with the panel's "Legacy Dungeons" toggle.
fn is_legacy_dungeon(name: &str) -> bool {
    name.strip_prefix("Legacy ")
        .is_some_and(|rest| !rest.is_empty())
}

/// The directions the icon view's keyboard navigation understands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum IconNav {
    Left,
    Right,
    Up,
    Down,
}

/// Where an arrow key moves the icon view's selection to, wrapping at both ends
/// of the tile list. `cols` is how many tiles a row holds, so Up/Down move by a
/// whole row (the list is not rectangular, hence the wrapped jump).
fn icon_nav_target(pos: usize, count: usize, cols: usize, dir: IconNav) -> Option<usize> {
    if count == 0 || cols == 0 || pos >= count {
        return None;
    }
    let jump = cols % count;
    Some(match dir {
        IconNav::Left => (pos + count - 1) % count,
        IconNav::Right => (pos + 1) % count,
        IconNav::Up => (pos + count - jump) % count,
        IconNav::Down => (pos + jump) % count,
    })
}

#[cfg(test)]
mod gating_tests {
    use super::*;

    #[test]
    fn is_legacy_dungeon_matches_the_legacy_family_only() {
        assert!(is_legacy_dungeon("Legacy Spider Den"));
        assert!(is_legacy_dungeon("Legacy The Shatters"));
        assert!(is_legacy_dungeon("Legacy Heroic Undead Lair"));
        assert!(!is_legacy_dungeon("Spider Den"));
        assert!(!is_legacy_dungeon("The Nest"));
        assert!(!is_legacy_dungeon("Legacy"));
        assert!(!is_legacy_dungeon("legacy spider den"));
        assert!(!is_legacy_dungeon(""));
    }

    #[test]
    fn icon_arrows_cycle_with_wrapping() {
        // Six tiles in rows of three.
        assert_eq!(icon_nav_target(0, 6, 3, IconNav::Right), Some(1));
        assert_eq!(icon_nav_target(2, 6, 3, IconNav::Right), Some(3));
        assert_eq!(icon_nav_target(5, 6, 3, IconNav::Right), Some(0));
        assert_eq!(icon_nav_target(0, 6, 3, IconNav::Left), Some(5));
        // Vertical moves are a whole row, wrapping past the ends.
        assert_eq!(icon_nav_target(1, 6, 3, IconNav::Down), Some(4));
        assert_eq!(icon_nav_target(3, 6, 3, IconNav::Down), Some(0));
        assert_eq!(icon_nav_target(4, 6, 3, IconNav::Up), Some(1));
        assert_eq!(icon_nav_target(1, 6, 3, IconNav::Up), Some(4));
        // A ragged last row still wraps around the end of the list.
        assert_eq!(icon_nav_target(4, 5, 3, IconNav::Down), Some(2));
        assert_eq!(icon_nav_target(1, 5, 3, IconNav::Up), Some(3));
        // No tile below or above (a single row): the selection stays put.
        assert_eq!(icon_nav_target(1, 2, 4, IconNav::Down), Some(1));
        assert_eq!(icon_nav_target(1, 2, 4, IconNav::Up), Some(1));
        // Empty lists, unknown positions and unknown column counts have no target.
        assert_eq!(icon_nav_target(0, 0, 3, IconNav::Right), None);
        assert_eq!(icon_nav_target(5, 5, 3, IconNav::Right), None);
        assert_eq!(icon_nav_target(0, 6, 0, IconNav::Down), None);
    }

    #[test]
    fn realmshark_time_and_items_follow_the_normalized_row() {
        use realmhound_core::realmshark_import::{RealmSharkDungeon, RealmSharkStats};

        // RealmShark keys the realm as "The Realm"; the merged row is "Realm".
        let mut panel = TrophyHallPanel::new();
        panel.data_source = DataSource::RealmShark;
        panel.realmshark_data = Some(RealmSharkStats {
            dungeons: [(
                "The Realm".to_string(),
                RealmSharkDungeon {
                    name: "The Realm".to_string(),
                    completions: 12,
                    total_time_ms: 3_600_000,
                    items: vec![DungeonItemStat {
                        item_id: 2608,
                        item_name: String::new(),
                        total_count: 4,
                        bag_type_counts: Vec::new(),
                    }],
                    mob_items: Vec::new(),
                },
            )]
            .into_iter()
            .collect(),
        });

        panel.rebuild_index(None, &AccountData::new(), None);

        let row = panel
            .index_rows
            .iter()
            .find(|r| r.name == "Realm")
            .expect("the import merges into the Realm row");
        assert_eq!(row.rs_keys, vec!["The Realm".to_string()]);
        assert_eq!(row.total_items, 4, "the imported items land on the row");
        assert_eq!(
            row.time_ms, 3_600_000,
            "the imported time lands on the same row"
        );

        // ...and the detail page finds the import under its own key too.
        let (db_names, rs_keys) = panel.row_source_keys("Realm");
        panel.load_detail(&db_names, &rs_keys, None, "Realm");
        let detail = panel.detail_cache.as_ref().expect("detail loaded");
        assert_eq!(detail.items.len(), 1);
        assert_eq!(detail.items[0].item_id, 2608);
    }

    fn index_row(name: &str) -> IndexRow {
        IndexRow {
            name: name.to_string(),
            db_names: vec![name.to_string()],
            rs_keys: Vec::new(),
            total_items: 0,
            completions: 0,
            difficulty: None,
            time_ms: 0,
        }
    }

    #[test]
    fn dungeon_neighbours_follow_the_filtered_list() {
        let neighbours = |panel: &TrophyHallPanel, name: &str| {
            let (prev, next) = panel.detail_neighbours(name);
            (prev.map(|(n, _)| n), next.map(|(n, _)| n))
        };

        let mut panel = TrophyHallPanel::new();
        panel.index_rows = vec![
            index_row("Better Gardens"),
            index_row("Spectral Penitentiary"),
            index_row("The Nest"),
            index_row("Legacy Spider Den"),
        ];

        // Legacy dungeons are listed by default, so the Legacy row is the last
        // stop on the walk and the first dungeon has nothing before it.
        assert_eq!(panel.visible_indices(), vec![0, 1, 2, 3]);
        assert_eq!(
            neighbours(&panel, "Better Gardens"),
            (None, Some("Spectral Penitentiary".to_string()))
        );
        assert_eq!(
            neighbours(&panel, "Spectral Penitentiary"),
            (
                Some("Better Gardens".to_string()),
                Some("The Nest".to_string())
            )
        );
        assert_eq!(
            neighbours(&panel, "Legacy Spider Den"),
            (Some("The Nest".to_string()), None)
        );

        // Hiding Legacy dungeons drops that row from the walk, so the dungeon
        // before it becomes the last stop and it loses its neighbours.
        panel.show_legacy_dungeons = false;
        assert_eq!(panel.visible_indices(), vec![0, 1, 2]);
        assert_eq!(
            neighbours(&panel, "The Nest"),
            (Some("Spectral Penitentiary".to_string()), None)
        );
        assert_eq!(neighbours(&panel, "Legacy Spider Den"), (None, None));

        // The search box narrows the list too.
        panel.show_legacy_dungeons = true;
        panel.search_query = "nest".to_string();
        assert_eq!(panel.visible_indices(), vec![2]);
        assert_eq!(neighbours(&panel, "The Nest"), (None, None));
    }

    #[test]
    fn legacy_toggle_defaults_on() {
        let panel = TrophyHallPanel::new();
        assert!(panel.show_legacy_dungeons());
        assert!(
            realmhound_core::settings::TrophyHallSettings::default().show_legacy_dungeons,
            "a fresh settings file must list Legacy dungeons"
        );
    }

    #[test]
    fn show_item_rarities_defaults_on() {
        assert!(TrophyHallPanel::new().show_item_rarities());
        assert!(
            realmhound_core::settings::TrophyHallSettings::default().show_item_rarities,
            "a fresh settings file must show discovered item rarities"
        );
    }

    #[test]
    fn highest_discovered_rarity_uses_the_best_recorded_slot_count() {
        let mut panel = TrophyHallPanel::new();
        panel
            .rarity_seen
            .insert(1, [0u8, 2, 3].into_iter().collect());
        assert_eq!(panel.highest_discovered_rarity(1), Some(3));

        // Common-only and unknown items stay unslotted.
        panel.rarity_seen.insert(2, [0u8].into_iter().collect());
        assert_eq!(panel.highest_discovered_rarity(2), None);
        assert_eq!(panel.highest_discovered_rarity(3), None);

        // Defensive clamp for malformed history.
        panel.rarity_seen.insert(4, [9u8].into_iter().collect());
        assert_eq!(panel.highest_discovered_rarity(4), Some(4));
    }

    #[test]
    fn runs_counter_is_hidden_for_realm_and_vault() {
        assert!(runs_apply_to("The Nest"));
        assert!(runs_apply_to("Legacy Spider Den"));
        assert!(!runs_apply_to("Realm"));
        assert!(!runs_apply_to("Vault"));
    }

    #[test]
    fn realmshark_gating_requires_a_bound_import_path() {
        let mut panel = TrophyHallPanel::new();
        // No account selected: no import path, RealmShark disabled.
        assert!(!panel.has_realmshark_path());
        // Import is a no-op (never opens a file dialog) with no selected account.
        panel.import_realmshark();
        assert!(!panel.realmshark_loaded());

        // Binding a compatibility import path enables the selection gate.
        panel.set_realmshark_import_path(Some(std::path::PathBuf::from("imports/dungeon.stats")));
        assert!(panel.has_realmshark_path());

        // Clearing it disables RealmShark again.
        panel.set_realmshark_import_path(None);
        assert!(!panel.has_realmshark_path());
    }

    #[test]
    fn realmshark_auto_loads_when_import_path_is_bound() {
        let temp = tempfile::tempdir().unwrap();
        let import_path = temp.path().join("dungeon.stats");
        std::fs::write(&import_path, br#"{"data":{}}"#).unwrap();
        let mut panel = TrophyHallPanel::new();
        panel.set_realmshark_import_path(Some(import_path));

        panel.refresh_if_stale(
            None,
            &AccountData::new(),
            0,
            None,
            crate::panels::DataRevisions::default(),
        );

        assert!(panel.realmshark_loaded());
    }

    #[test]
    fn switching_data_source_cancels_stale_refresh_result() {
        let temp = tempfile::tempdir().unwrap();
        let loot_path = temp.path().join("loot.db");
        let combat_path = temp.path().join("combat.db");
        let mut loot = LootDatabase::open_writer(&loot_path, None).unwrap();
        loot.insert_loot_drop(&realmhound_core::loot::NewLootDrop {
            timestamp: 1_000,
            player: realmhound_core::loot::PlayerSnapshot {
                dungeon: "The Shatters".to_string(),
                map_seed: 1,
                char_id: 1,
                object_id: 1,
                name: "Tester".to_string(),
                class_id: 768,
                skin_id: 0,
                tex1: 0,
                tex2: 0,
                fame: 100,
                is_seasonal: false,
                exalt_bonus: 0,
                loot_drop_active: false,
                loot_tier_active: false,
            },
            bag_type: realmhound_core::loot::LootBagType::White,
            mob_type: 1,
            mob_name: "Boss".to_string(),
            items: Vec::new(),
        })
        .unwrap();
        let reader = LootDatabase::open_reader_at(&loot_path).unwrap();

        let mut panel = TrophyHallPanel::new();
        panel.set_database_paths(loot_path, combat_path);
        let ctx = egui::Context::default();
        let account = AccountData::new();
        let revs = crate::panels::DataRevisions {
            loot: 1,
            ..Default::default()
        };

        panel.schedule_refresh_if_stale(Some(&reader), &account, 0, None, revs, &ctx);
        assert!(panel.refresh_slot.is_pending());

        // Switch data source before the RealmHound refresh completes.
        panel.set_data_source(DataSource::RealmShark);
        panel.schedule_refresh_if_stale(Some(&reader), &account, 0, None, revs, &ctx);
        assert_eq!(panel.cached_data_source, Some(DataSource::RealmShark));

        let deadline = Instant::now() + Duration::from_secs(5);
        while panel.refresh_slot.is_pending() {
            panel.poll_background_tasks(&account, &ctx);
            assert!(Instant::now() < deadline, "refresh worker timed out");
            std::thread::sleep(Duration::from_millis(1));
        }
        panel.poll_background_tasks(&account, &ctx);

        assert_eq!(panel.cached_data_source, Some(DataSource::RealmShark));
    }
}
