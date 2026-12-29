//! Loot panel - displays loot drops with filters and history.
//!

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::time::{Duration as StdDuration, Instant};

use crate::ui_ext::HoverTooltipExt;
use chrono::{DateTime, Duration, Local, NaiveDate, NaiveTime, TimeZone, Utc};
use eframe::egui::{self, Color32, RichText, ScrollArea};
use realmhound_core::{
    assets::get_dungeon_portal_map,
    combat::{CombatDatabase, FightSelection},
    loot::{LootBagType, LootDatabase, LootDropRecord, LootItemRecord, SourceFilters},
};

use crate::async_slot::AsyncSlot;
use crate::panels::character_card::{format_fame, render_fame_icon};
use crate::panels::loot_filters::{render_filter_bar, LootFilters, PropertyFilters};
use crate::panels::{AppAction, Panel, PanelContext};
use crate::rendering::SpriteRenderer;

/// Date range filter for history.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DateFilter {
    Today,
    Last24Hours,
    ThisWeek,
    ThisMonth,
    AllTime,
    /// User-defined inclusive date range (local days).
    Custom {
        start: NaiveDate,
        end: NaiveDate,
    },
}

impl Default for DateFilter {
    fn default() -> Self {
        DateFilter::AllTime
    }
}

impl DateFilter {
    /// Dropdown options shared by Loot History and Combat History.
    pub const DROPDOWN_OPTIONS: &'static [(&'static str, &'static str)] = &[
        ("today", "Today"),
        ("24h", "Last 24h"),
        ("week", "This Week"),
        ("month", "This Month"),
        ("all", "All Time"),
        ("custom", "Custom"),
    ];

    /// Dropdown key corresponding to this filter variant.
    pub fn as_key(&self) -> &'static str {
        match self {
            DateFilter::Today => "today",
            DateFilter::Last24Hours => "24h",
            DateFilter::ThisWeek => "week",
            DateFilter::ThisMonth => "month",
            DateFilter::AllTime => "all",
            DateFilter::Custom { .. } => "custom",
        }
    }

    /// Resolve a dropdown key into a [`DateFilter`], preserving an active
    /// custom range when `"custom"` is re-selected.
    pub fn from_key(key: &str, current: DateFilter) -> DateFilter {
        match key {
            "today" => DateFilter::Today,
            "24h" => DateFilter::Last24Hours,
            "week" => DateFilter::ThisWeek,
            "month" => DateFilter::ThisMonth,
            "all" => DateFilter::AllTime,
            "custom" => {
                if matches!(current, DateFilter::Custom { .. }) {
                    current
                } else {
                    let today = Local::now().date_naive();
                    DateFilter::Custom {
                        start: today - Duration::days(30),
                        end: today,
                    }
                }
            }
            _ => DateFilter::AllTime,
        }
    }

    /// Get the inclusive (start, end) timestamps for this filter, in milliseconds.
    pub fn range_millis(&self) -> (i64, i64) {
        self.range_millis_at(Local::now())
    }

    /// [`Self::range_millis`] with an injected clock. Calendar days are the
    /// clock's own, so "Today" starts at the user's midnight rather than UTC's.
    fn range_millis_at<Tz: TimeZone>(&self, now: DateTime<Tz>) -> (i64, i64) {
        let tz = now.timezone();
        let end_now = now.timestamp_millis();
        match self {
            DateFilter::Today => (day_start_millis(&tz, now.date_naive()), end_now),
            DateFilter::Last24Hours => (end_now - Duration::hours(24).num_milliseconds(), end_now),
            DateFilter::ThisWeek => (end_now - Duration::days(7).num_milliseconds(), end_now),
            DateFilter::ThisMonth => (end_now - Duration::days(30).num_milliseconds(), end_now),
            DateFilter::AllTime => (0, end_now),
            DateFilter::Custom { start, end } => {
                // Guard against an inverted range by swapping if needed.
                let (lo, hi) = if start <= end {
                    (*start, *end)
                } else {
                    (*end, *start)
                };
                let next_day = hi.succ_opt().unwrap_or(hi);
                (
                    day_start_millis(&tz, lo),
                    day_start_millis(&tz, next_day) - 1,
                )
            }
        }
    }
}

/// First instant of `date` in `tz`, in milliseconds. Some zones change their
/// clocks at midnight, so the day may only begin an hour later.
fn day_start_millis<Tz: TimeZone>(tz: &Tz, date: NaiveDate) -> i64 {
    let midnight = date.and_time(NaiveTime::MIN);
    (0..=8)
        .find_map(|quarters| {
            tz.from_local_datetime(&(midnight + Duration::minutes(15 * quarters)))
                .earliest()
        })
        .map(|start| start.timestamp_millis())
        .unwrap_or_else(|| midnight.and_utc().timestamp_millis())
}

/// Click action from history row icons.
#[derive(Debug, Clone)]
pub enum HistoryClickAction {
    /// Filter by mob (type ID, name)
    FilterMob(i32, String),
    /// Filter by dungeon (name)
    FilterDungeon(String),
    /// Filter by character (char ID, name, icon_id)
    FilterChar(i32, String, i32),
    /// Filter by item (item ID, name)
    FilterItem(i32, String),
    /// Open the linked fight for this drop ID.
    OpenFight(i64),
}

/// Cached autocomplete data from database.
#[derive(Debug, Clone, Default)]
struct AutocompleteCache {
    /// All distinct dungeons
    dungeons: Vec<String>,
    /// All distinct mobs (type_id, name)
    mobs: Vec<(i32, String)>,
    /// All distinct items (item_id, name)
    items: Vec<(i32, String)>,
    /// Whether cache has been loaded
    loaded: bool,
}

/// Search result entry for keyboard navigation in autocomplete.
#[derive(Clone)]
enum SearchResult {
    Dungeon {
        name: String,
        icon_id: i32,
        display_name: String,
    },
    Enemy {
        mob_type: i32,
        name: String,
    },
    Item {
        item_id: i32,
        name: String,
    },
}

type FightLinkResult = Result<Vec<(i64, Option<FightSelection>)>, String>;

struct PendingFightLinks {
    generation: u64,
    start: usize,
    result: Receiver<FightLinkResult>,
    handle: Option<std::thread::JoinHandle<()>>,
}

#[derive(Default)]
struct FightLinkCache {
    links: HashMap<i64, FightSelection>,
    resolved: usize,
    generation: u64,
    combat_rev: Option<u64>,
    pending: Option<PendingFightLinks>,
    retry_at: Option<Instant>,
}

impl FightLinkCache {
    const BATCH_SIZE: usize = 100;
    const RETRY_DELAY: StdDuration = StdDuration::from_secs(1);

    fn reset(&mut self) {
        self.links.clear();
        self.revalidate();
    }

    fn revalidate(&mut self) {
        self.resolved = 0;
        self.generation = self.generation.wrapping_add(1);
        self.retry_at = None;
        // Keep the receiver until the old batch finishes so resets cannot spawn
        // overlapping workers. Its generation prevents stale results applying.
    }

    fn refresh(
        &mut self,
        drops: &[LootDropRecord],
        combat_rev: u64,
        path: &Path,
        ctx: &egui::Context,
    ) {
        if let Some(retry_at) = self.retry_at {
            if retry_at > Instant::now() {
                ctx.request_repaint_after(retry_at.saturating_duration_since(Instant::now()));
                return;
            }
            self.retry_at = None;
        }

        if self.combat_rev != Some(combat_rev) {
            self.revalidate();
            self.combat_rev = Some(combat_rev);
        }

        if let Some(pending) = &self.pending {
            let result = match pending.result.try_recv() {
                Ok(result) => result,
                Err(TryRecvError::Empty) => return,
                Err(TryRecvError::Disconnected) => {
                    Err("fight-link worker disconnected before returning results".to_string())
                }
            };
            let pending = self.pending.take().unwrap();
            if let Some(handle) = pending.handle {
                let _ = handle.join();
            }
            if pending.generation == self.generation {
                match result {
                    Ok(links) => {
                        self.resolved = pending.start + links.len();
                        for (id, selection) in links {
                            if let Some(selection) = selection {
                                self.links.insert(id, selection);
                            } else {
                                self.links.remove(&id);
                            }
                        }
                    }
                    Err(error) => {
                        self.failed(error, ctx);
                        return;
                    }
                }
            }
        }

        if self.resolved >= drops.len() {
            return;
        }
        let end = (self.resolved + Self::BATCH_SIZE).min(drops.len());
        let batch: Vec<_> = drops[self.resolved..end]
            .iter()
            .map(|drop| (drop.id, drop.map_seed, drop.mob_type, drop.timestamp))
            .collect();
        let path = path.to_path_buf();
        let (tx, result) = mpsc::channel();
        let repaint = ctx.clone();
        match std::thread::Builder::new()
            .name("loot-fight-links".to_string())
            .spawn(move || {
                let result = (|| {
                    let reader = CombatDatabase::open_reader_at(&path)?;
                    batch
                        .into_iter()
                        .map(|(id, seed, mob, timestamp)| {
                            reader
                                .find_killed_fight(seed, mob, timestamp)
                                .map(|selection| (id, selection))
                        })
                        .collect::<Result<Vec<_>, _>>()
                })()
                .map_err(|error| format!("resolving loot fight links: {error}"));
                let _ = tx.send(result);
                repaint.request_repaint();
            }) {
            Ok(handle) => {
                self.pending = Some(PendingFightLinks {
                    generation: self.generation,
                    start: self.resolved,
                    result,
                    handle: Some(handle),
                });
            }
            Err(error) => self.failed(format!("starting fight-link worker: {error}"), ctx),
        }
    }

    fn failed(&mut self, error: String, ctx: &egui::Context) {
        tracing::warn!("[LOOT] {error}; retrying fight links");
        self.retry_at = Some(Instant::now() + Self::RETRY_DELAY);
        ctx.request_repaint_after(Self::RETRY_DELAY);
    }

    fn drain(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        if let Some(pending) = self.pending.take() {
            drop(pending.result);
            if let Some(handle) = pending.handle {
                let _ = handle.join();
            }
        }
    }
}

/// Loot panel state.
struct HistoryLoadResult {
    offset: i64,
    total_count: Option<i64>,
    drops: Vec<LootDropRecord>,
}

struct AutocompleteLoadResult {
    dungeons: Vec<String>,
    mobs: Vec<(i32, String)>,
    items: Vec<(i32, String)>,
}

const LOOT_ASYNC_RETRY_DELAY: StdDuration = StdDuration::from_secs(1);

pub struct LootPanel {
    /// Bag type filters (display filters)
    filters: LootFilters,
    /// Item-property display filters (UT / ST / Shiny)
    prop_filters: PropertyFilters,
    sql_prop_filters: Option<PropertyFilters>,
    /// Source filters for history (mob, dungeon, character)
    source_filters: SourceFilters,
    /// History: date range filter
    history_date_filter: DateFilter,
    /// History: cached drops from DB
    history_drops: Vec<LootDropRecord>,
    /// Drop id to correlated fight/encounter selection.
    fight_links: FightLinkCache,
    /// Pending cross-panel fight open action.
    pending_open_fight: Option<FightSelection>,
    pending_loot_mutated: bool,
    /// History: current page offset
    history_offset: i64,
    /// History: whether more results are available
    history_has_more: bool,
    /// History: total count of matching drops (for display)
    history_total_count: Option<i64>,
    /// History: needs refresh
    history_needs_refresh: bool,
    /// History: cached white bag count (updated on load)
    history_white_count: usize,
    /// History: cached orange bag count (updated on load)
    history_orange_count: usize,
    /// History: cached red bag count (updated on load)
    history_red_count: usize,
    /// Search: text input
    search_text: String,
    /// Search: autocomplete cache
    autocomplete_cache: AutocompleteCache,
    /// Search: whether popup is showing
    search_popup_open: bool,
    /// Search: keyboard-selected index in results (None = no selection)
    search_selected_index: Option<usize>,
    /// Search: previous search text (to detect changes and reset selection)
    search_prev_text: String,
    /// When set, the history list scrolls back to the top on the next render
    /// (used to reset scroll position when the tab is (re)activated).
    reset_scroll_pending: bool,
    /// Drop ids checked for batch deletion.
    selected_for_delete: std::collections::HashSet<i64>,
    /// Drop ids queued for deletion, awaiting confirmation.
    pending_delete: Option<Vec<i64>>,
    /// Last observed vertical scroll offset of the history list, so PageUp/
    /// PageDown can compute a target offset relative to the current position.
    history_scroll_offset: f32,
    /// Loot history database path for background readers and delete writer. Injected so
    /// the panel resolves no path itself.
    loot_db_path: PathBuf,
    /// Paired combat history database path, threaded to the delete writer so its
    /// schema initialization keeps the same Unknown-source backfill behavior.
    combat_db_path: PathBuf,
    /// Background worker slot for paged history queries.
    history_slot: AsyncSlot<Result<HistoryLoadResult, String>>,
    history_retry_at: Option<Instant>,
    /// Background worker slot for autocomplete distinct queries.
    autocomplete_slot: AsyncSlot<Result<AutocompleteLoadResult, String>>,
    autocomplete_retry_at: Option<Instant>,
    /// Background worker slot for batch deletion (holds a short-lived writer).
    delete_slot: AsyncSlot<Result<usize, String>>,
}

impl Default for LootPanel {
    fn default() -> Self {
        let filters = LootFilters::default();
        let mut source_filters = SourceFilters::default();
        source_filters.set_bag_types(filters.visible_bag_type_ids());

        Self {
            filters,
            prop_filters: PropertyFilters::default(),
            sql_prop_filters: None,
            source_filters,
            history_date_filter: DateFilter::AllTime,
            history_drops: Vec::new(),
            fight_links: FightLinkCache::default(),
            pending_open_fight: None,
            pending_loot_mutated: false,
            history_offset: 0,
            history_has_more: false,
            history_total_count: None,
            history_needs_refresh: true,
            history_white_count: 0,
            history_orange_count: 0,
            history_red_count: 0,
            search_text: String::new(),
            autocomplete_cache: AutocompleteCache::default(),
            search_popup_open: false,
            search_selected_index: None,
            search_prev_text: String::new(),
            reset_scroll_pending: false,
            selected_for_delete: std::collections::HashSet::new(),
            pending_delete: None,
            history_scroll_offset: 0.0,
            loot_db_path: PathBuf::new(),
            combat_db_path: PathBuf::new(),
            history_slot: AsyncSlot::new(),
            history_retry_at: None,
            autocomplete_slot: AsyncSlot::new(),
            autocomplete_retry_at: None,
            delete_slot: AsyncSlot::new(),
        }
    }
}

impl LootPanel {
    /// Create a new loot panel with settings loaded from LootSettings.
    pub fn new_with_settings(settings: &realmhound_core::settings::LootSettings) -> Self {
        let filters = LootFilters {
            show_brown: settings.visible_bags.get(&0).copied().unwrap_or(true),
            show_pink: settings.visible_bags.get(&1).copied().unwrap_or(true),
            show_purple: settings.visible_bags.get(&2).copied().unwrap_or(true),
            show_teal: settings.visible_bags.get(&3).copied().unwrap_or(true),
            show_blue: settings.visible_bags.get(&4).copied().unwrap_or(true),
            show_gold: settings.visible_bags.get(&5).copied().unwrap_or(true),
            show_orange: settings.visible_bags.get(&6).copied().unwrap_or(true),
            show_white: settings.visible_bags.get(&7).copied().unwrap_or(true),
            show_red: settings.visible_bags.get(&8).copied().unwrap_or(true),
            show_egg: settings.visible_bags.get(&9).copied().unwrap_or(true),
        };

        let mut source_filters = SourceFilters::default();
        source_filters.set_bag_types(filters.visible_bag_type_ids());

        Self {
            filters,
            prop_filters: PropertyFilters::default(),
            sql_prop_filters: None,
            source_filters,
            history_date_filter: DateFilter::AllTime,
            history_drops: Vec::new(),
            fight_links: FightLinkCache::default(),
            pending_open_fight: None,
            pending_loot_mutated: false,
            history_offset: 0,
            history_has_more: false,
            history_total_count: None,
            history_needs_refresh: true,
            history_white_count: 0,
            history_orange_count: 0,
            history_red_count: 0,
            search_text: String::new(),
            autocomplete_cache: AutocompleteCache::default(),
            search_popup_open: false,
            search_selected_index: None,
            search_prev_text: String::new(),
            reset_scroll_pending: false,
            selected_for_delete: std::collections::HashSet::new(),
            pending_delete: None,
            history_scroll_offset: 0.0,
            loot_db_path: PathBuf::new(),
            combat_db_path: PathBuf::new(),
            history_slot: AsyncSlot::new(),
            history_retry_at: None,
            autocomplete_slot: AsyncSlot::new(),
            autocomplete_retry_at: None,
            delete_slot: AsyncSlot::new(),
        }
    }

    /// Bind paths for deletion and the background combat-history reader.
    pub fn set_database_paths(&mut self, loot_db_path: PathBuf, combat_db_path: PathBuf) {
        self.fight_links.reset();
        self.fight_links.combat_rev = None;
        self.loot_db_path = loot_db_path;
        self.combat_db_path = combat_db_path;
    }

    /// Block until any background DB reader/writer thread exits and closes its
    /// SQLite handle (required before Windows account deletion and exit).
    pub fn drain_background_readers(&mut self) {
        self.fight_links.drain();
        self.history_slot.drain();
        self.autocomplete_slot.drain();
        self.delete_slot.drain();
    }

    /// Get a reference to the current filters (for saving).
    pub fn filters(&self) -> &LootFilters {
        &self.filters
    }

    /// Re-read history and return to the top when the tab is (re)activated.
    pub fn reset_scroll(&mut self) {
        self.reset_history();
        self.invalidate_autocomplete_cache();
        self.reset_scroll_pending = true;
    }

    /// Render the loot panel.
    /// Returns true if filters were changed and settings should be saved.
    pub fn render<F, G>(
        &mut self,
        ui: &mut egui::Ui,
        sprite_renderer: &mut SpriteRenderer,
        get_label: F,
        get_appearance: G,
        shadcn: &crate::shadcn_ui::Shadcn,
    ) -> bool
    where
        F: Fn(i32) -> Option<String>,
        G: Fn(i32) -> Option<(i32, u32, u32)>,
    {
        // Snapshot filters before UI
        let filters_before = self.filters.clone();
        let prop_before = self.prop_filters;

        // Filter toggles in header
        shadcn.header_band(ui, shadcn.secondary_header_fill(), |ui| {
            shadcn.band_row(ui, |ui| {
                render_filter_bar(
                    ui,
                    sprite_renderer,
                    &mut self.filters,
                    &mut self.prop_filters,
                    shadcn,
                );
            });
        });

        let filters_changed = self.filters != filters_before;
        if filters_changed {
            self.source_filters
                .set_bag_types(self.filters.visible_bag_type_ids());
        }
        if filters_changed || self.prop_filters != prop_before {
            self.reset_history();
        }

        // Render history directly
        self.render_history(ui, sprite_renderer, &get_label, &get_appearance, shadcn);

        // Batch-delete confirmation + execution.
        self.render_delete_confirm(ui, shadcn);

        filters_changed
    }

    /// Render a small bag-count stat: a 16px bag sprite followed by the count.
    /// Always rendered (even when the count is 0) so the stats block keeps a
    /// stable width.
    fn render_bag_stat(
        ui: &mut egui::Ui,
        sprite_renderer: &mut SpriteRenderer,
        bag_id: i32,
        count: usize,
        color: Color32,
    ) {
        let (rect, _) = ui.allocate_exact_size(egui::vec2(16.0, 16.0), egui::Sense::hover());
        sprite_renderer.draw_outlined_sprite_in_rect(ui, bag_id, rect);
        ui.add_space(2.0);
        // Fixed-width count column (fits 2 digits) so the block width stays
        // stable as counts grow while scrolling/loading more.
        ui.allocate_ui_with_layout(
            egui::vec2(18.0, 16.0),
            egui::Layout::left_to_right(egui::Align::Center),
            |ui| {
                ui.label(RichText::new(count.to_string()).color(color).size(12.0));
            },
        );
        ui.add_space(4.0);
    }

    /// Render bag icon by raw ID (for history where bag type might be unknown).
    fn render_bag_icon_by_id(
        ui: &mut egui::Ui,
        bag_id: i32,
        bag_type: Option<LootBagType>,
        sprite_renderer: &mut SpriteRenderer,
        size: f32,
    ) {
        // Allocate space for the icon (same size as item tiles)
        let (rect, response) = ui.allocate_exact_size(egui::vec2(size, size), egui::Sense::hover());

        // Try to render sprite with contour outline
        if !sprite_renderer.draw_outlined_sprite_in_rect(ui, bag_id, rect) {
            // Fallback to emoji based on bag type (or "?" for unknown)
            let icon = match bag_type {
                Some(LootBagType::White) | Some(LootBagType::BoostedWhite) => "⬜",
                Some(LootBagType::Orange) | Some(LootBagType::BoostedOrange) => "🟧",
                Some(LootBagType::Red) | Some(LootBagType::BoostedRed) => "🟥",
                Some(LootBagType::Gold) | Some(LootBagType::BoostedGold) => "🟨",
                Some(LootBagType::Egg) | Some(LootBagType::BoostedEgg) => "🥚",
                Some(LootBagType::Blue) | Some(LootBagType::BoostedBlue) => "🟦",
                Some(LootBagType::Teal) | Some(LootBagType::BoostedTeal) => "🩵",
                Some(LootBagType::Purple) | Some(LootBagType::BoostedPurple) => "🟪",
                Some(LootBagType::Pink) | Some(LootBagType::BoostedPink) => "🩷",
                Some(LootBagType::Brown) | Some(LootBagType::BoostedBrown) => "🟫",
                Some(LootBagType::Soulbound) => "🔒",
                None => "❓",
            };
            ui.painter().text(
                rect.center(),
                egui::Align2::CENTER_CENTER,
                icon,
                egui::FontId::proportional(size * 0.63),
                Color32::WHITE,
            );
        }

        let tooltip = match bag_type {
            Some(bt) => bt.name().to_string(),
            None => format!("Unknown bag (ID: {})", bag_id),
        };
        response.hover_tip(tooltip);
    }

    /// Render dungeon portal sprite (clickable version for history).
    /// Returns Some(dungeon_name) if clicked.
    fn render_dungeon_sprite_clickable(
        ui: &mut egui::Ui,
        dungeon: &str,
        sprite_renderer: &mut SpriteRenderer,
    ) -> Option<String> {
        if Self::render_dungeon_sprite_impl(ui, dungeon, sprite_renderer, true, 38.0) {
            Some(dungeon.to_string())
        } else {
            None
        }
    }

    /// Internal: render dungeon sprite, returns true if clicked.
    fn render_dungeon_sprite_impl(
        ui: &mut egui::Ui,
        dungeon: &str,
        sprite_renderer: &mut SpriteRenderer,
        clickable: bool,
        size: f32,
    ) -> bool {
        let sense = if clickable {
            egui::Sense::click()
        } else {
            egui::Sense::hover()
        };
        let (rect, response) = ui.allocate_exact_size(egui::vec2(size, size), sense);

        if !ui.is_rect_visible(rect) {
            return false;
        }

        // Get the dungeon portal mapping
        let portal_map = get_dungeon_portal_map();
        let display_name = portal_map.normalize_dungeon_name(dungeon);
        let portal_id = portal_map.get_portal_id(dungeon);

        // Try to draw portal sprite with contour outline
        let sprite_drawn = if let Some(id) = portal_id {
            sprite_renderer.draw_outlined_sprite_in_rect(ui, id, rect)
        } else {
            false
        };

        // Fallback if no sprite
        if !sprite_drawn {
            ui.painter().text(
                rect.center(),
                egui::Align2::CENTER_CENTER,
                "🚪",
                egui::FontId::proportional(size * 0.58),
                Color32::from_rgb(150, 180, 200),
            );
        }

        // Hover highlight for clickable
        if clickable && response.hovered() {
            ui.painter().rect_stroke(
                rect,
                3.0,
                egui::Stroke::new(2.0_f32, Color32::from_rgb(100, 150, 200)),
                egui::StrokeKind::Outside,
            );
            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        }

        // Tooltip shows dungeon name with click hint
        let tooltip = if clickable {
            format!("{}\n(Click to filter)", display_name)
        } else {
            display_name
        };
        let response = response.hover_tip(tooltip);

        response.clicked()
    }

    /// Render mob sprite (clickable version for history).
    /// Returns Some((mob_type, mob_name)) if clicked.
    fn render_mob_sprite_clickable(
        ui: &mut egui::Ui,
        mob_type: i32,
        mob_name: &str,
        sprite_renderer: &mut SpriteRenderer,
    ) -> Option<(i32, String)> {
        if Self::render_mob_sprite_impl(ui, mob_type, mob_name, sprite_renderer, true, 38.0) {
            Some((mob_type, mob_name.to_string()))
        } else {
            None
        }
    }

    /// Internal: render mob sprite, returns true if clicked.
    fn render_mob_sprite_impl(
        ui: &mut egui::Ui,
        mob_type: i32,
        mob_name: &str,
        sprite_renderer: &mut SpriteRenderer,
        clickable: bool,
        size: f32,
    ) -> bool {
        // Never render an environmental structure (wall/gate/pillar) as a drop
        // source, even if a legacy row stored one; fall back to the "?" marker.
        let valid_source = mob_type > 0
            && realmhound_core::assets::get_asset_manager().is_valid_drop_source(mob_type);
        let sense = if clickable {
            egui::Sense::click()
        } else {
            egui::Sense::hover()
        };
        let (rect, response) = ui.allocate_exact_size(egui::vec2(size, size), sense);

        // Only draw if visible
        if !ui.is_rect_visible(rect) {
            return false;
        }

        // Try to draw mob sprite with contour outline
        let sprite_drawn = if valid_source {
            sprite_renderer.draw_outlined_sprite_in_rect(ui, mob_type, rect)
        } else {
            false
        };

        // If no sprite was drawn, show "?" overlay
        if !sprite_drawn {
            ui.painter().text(
                rect.center(),
                egui::Align2::CENTER_CENTER,
                "?",
                egui::FontId::monospace(size * 0.63),
                Color32::from_rgb(180, 150, 200),
            );
        }

        // Hover highlight for clickable
        if clickable && response.hovered() {
            ui.painter().rect_stroke(
                rect,
                3.0,
                egui::Stroke::new(2.0_f32, Color32::from_rgb(150, 100, 200)),
                egui::StrokeKind::Outside,
            );
            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        }

        // A seasonally-reskinned source shows its current asset name for every
        // record, so old entries read uniformly with the active season.
        let live_name = (valid_source
            && realmhound_core::assets::encounter_variant_types(mob_type).len() > 1)
            .then(|| realmhound_core::assets::get_asset_manager().object_name(mob_type))
            .flatten();
        let mob_name = live_name.as_deref().unwrap_or(mob_name);

        // Show mob name in tooltip with click hint
        let name = if !valid_source || mob_name.is_empty() {
            "Unknown"
        } else {
            mob_name
        };
        let tooltip = if clickable {
            format!("{}\n(Click to filter)", name)
        } else {
            name.to_string()
        };
        let response = response.hover_tip(tooltip);

        response.clicked()
    }

    /// Render character sprite (clickable version for history).
    /// Returns Some((char_id, display_name, icon_id)) if clicked.
    /// display_name will be the custom label if set, otherwise the in-game name.
    fn render_character_sprite_clickable(
        ui: &mut egui::Ui,
        icon_id: i32,
        char_id: i32,
        char_name: &str,
        custom_label: Option<&str>,
        exalt_bonus: i32,
        is_seasonal: bool,
        tex1: u32,
        tex2: u32,
        sprite_renderer: &mut SpriteRenderer,
    ) -> Option<(i32, String, i32)> {
        if Self::render_character_sprite_impl(
            ui,
            icon_id,
            char_id,
            char_name,
            custom_label,
            exalt_bonus,
            is_seasonal,
            tex1,
            tex2,
            sprite_renderer,
            true,
        ) {
            // Use custom label if set, otherwise fall back to in-game name
            let display_name = custom_label
                .map(|s| s.to_string())
                .unwrap_or_else(|| char_name.to_string());
            Some((char_id, display_name, icon_id))
        } else {
            None
        }
    }

    /// Internal: render character sprite, returns true if clicked.
    fn render_character_sprite_impl(
        ui: &mut egui::Ui,
        icon_id: i32,
        char_id: i32,
        char_name: &str,
        custom_label: Option<&str>,
        exalt_bonus: i32,
        is_seasonal: bool,
        tex1: u32,
        tex2: u32,
        sprite_renderer: &mut SpriteRenderer,
        clickable: bool,
    ) -> bool {
        let sense = if clickable {
            egui::Sense::click()
        } else {
            egui::Sense::hover()
        };
        let (rect, response) = ui.allocate_exact_size(egui::vec2(38.0, 38.0), sense);

        // Only draw if visible
        if !ui.is_rect_visible(rect) {
            return false;
        }

        // Try to draw character sprite with dye compositing and contour outline, direction=6 (facing right)
        let sprite_drawn = if icon_id > 0 {
            sprite_renderer.draw_dyed_outlined_character_sprite(ui, icon_id, rect, 6, tex1, tex2)
        } else {
            false
        };

        // If no sprite was drawn, show character icon fallback
        if !sprite_drawn {
            ui.painter().text(
                rect.center(),
                egui::Align2::CENTER_CENTER,
                "👤",
                egui::FontId::proportional(22.0),
                Color32::from_rgb(180, 180, 200),
            );
        }

        // Hover highlight for clickable
        if clickable && response.hovered() {
            ui.painter().rect_stroke(
                rect,
                3.0,
                egui::Stroke::new(2.0_f32, Color32::from_rgb(100, 200, 150)),
                egui::StrokeKind::Outside,
            );
            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        }

        // Build tooltip with character info
        let mut tooltip = if !char_name.is_empty() {
            format!("{}", char_name)
        } else {
            format!("Char ID: {}", char_id)
        };
        if let Some(label) = custom_label {
            tooltip.push_str(&format!("\nLabel: {}", label));
        }
        if exalt_bonus > 0 {
            tooltip.push_str(&format!("\nExalt Bonus: {}%", exalt_bonus));
        }
        if is_seasonal {
            tooltip.push_str("\n🍂 Seasonal");
        }
        if clickable {
            tooltip.push_str("\n(Click to filter)");
        }

        let response = response.hover_tip(tooltip);

        response.clicked()
    }

    /// Format date for history display.
    fn format_date(timestamp_ms: i64) -> String {
        let dt = Utc
            .timestamp_millis_opt(timestamp_ms)
            .single()
            .map(|utc| utc.with_timezone(&Local));

        match dt {
            Some(local) => local.format("%Y-%m-%d %H:%M").to_string(),
            None => "????-??-?? ??:??".to_string(),
        }
    }

    /// Render the history browser.
    fn render_history<F, G>(
        &mut self,
        ui: &mut egui::Ui,
        sprite_renderer: &mut SpriteRenderer,
        get_label: &F,
        get_appearance: &G,
        shadcn: &crate::shadcn_ui::Shadcn,
    ) where
        F: Fn(i32) -> Option<String>,
        G: Fn(i32) -> Option<(i32, u32, u32)>,
    {
        // Date filter bar + search + source filters on same line
        let mut search_filter_applied = false;

        let prop_active = self.prop_filters.any();
        let (stat_white, stat_orange, stat_red) = (
            self.history_white_count,
            self.history_orange_count,
            self.history_red_count,
        );
        let stat_shown = self.history_drops.len();
        let total_count = self.history_total_count;

        shadcn.header_band_stacked_divided(ui, shadcn.secondary_header_fill(), |ui| {
            shadcn.band_row(ui, |ui| {
                // Batch-select controls on the far left, so the "Select" checkbox
                // sits directly above the per-row checkboxes.
                let all_selected = !self.history_drops.is_empty()
                    && self
                        .history_drops
                        .iter()
                        .all(|drop| self.selected_for_delete.contains(&drop.id));
                let mut select_all = all_selected;
                if ui
                    .checkbox(&mut select_all, "Select")
                    .hover_tip("Select every visible drop")
                    .changed()
                {
                    if all_selected {
                        for drop in &self.history_drops {
                            self.selected_for_delete.remove(&drop.id);
                        }
                    } else {
                        for drop in &self.history_drops {
                            self.selected_for_delete.insert(drop.id);
                        }
                    }
                }
                ui.separator();

                // Fixed-width drop-count stats block so the toolbar doesn't jump as
                // the numbers change on search. Sized for a 7-digit total and a
                // 4-digit loaded count; W/O/R bag counts are always shown.
                ui.allocate_ui_with_layout(
                    egui::vec2(400.0, 22.0),
                    egui::Layout::left_to_right(egui::Align::Center),
                    |ui| {
                        if let Some(total) = total_count {
                            if total as usize > stat_shown {
                                ui.label(format!(
                                    "History drops: {} ({} loaded)",
                                    total, stat_shown
                                ));
                            } else {
                                ui.label(format!("History drops: {}", total));
                            }
                        } else {
                            ui.label(format!("History drops: {}", stat_shown));
                        }
                        ui.add_space(6.0);
                        // Bag-count stats: white / orange / red bag sprites + counts,
                        // always shown so the block width is stable.
                        Self::render_bag_stat(
                            ui,
                            sprite_renderer,
                            LootBagType::White.id(),
                            stat_white,
                            Color32::from_rgb(230, 230, 230),
                        );
                        Self::render_bag_stat(
                            ui,
                            sprite_renderer,
                            LootBagType::Orange.id(),
                            stat_orange,
                            Color32::from_rgb(255, 165, 0),
                        );
                        Self::render_bag_stat(
                            ui,
                            sprite_renderer,
                            LootBagType::Red.id(),
                            stat_red,
                            Color32::from_rgb(255, 80, 80),
                        );
                    },
                );
                ui.separator();

                ui.label("Date Range:");

                let old_filter = self.history_date_filter;
                let mut date_key = Some(self.history_date_filter.as_key().to_string());
                shadcn.sel(
                    ui,
                    "history_date_filter",
                    &mut date_key,
                    120.0,
                    DateFilter::DROPDOWN_OPTIONS,
                );
                if let Some(key) = &date_key {
                    self.history_date_filter =
                        DateFilter::from_key(key.as_str(), self.history_date_filter);
                }

                // Inline calendar pickers when a custom range is active
                if let DateFilter::Custom { mut start, mut end } = self.history_date_filter {
                    shadcn.date_range_picker(ui, "loot_hist_range", &mut start, &mut end);
                    self.history_date_filter = DateFilter::Custom { start, end };
                }

                // If filter (or a custom date) changed, mark for refresh
                if old_filter != self.history_date_filter {
                    self.reset_history();
                }

                ui.separator();

                if shadcn
                    .btn(ui, "🔄")
                    .hover_tip("Refresh the page to see the latest drops")
                    .clicked()
                {
                    self.reset_history();
                }

                ui.separator();

                // Search bar inline
                if self.render_search_bar(ui, sprite_renderer, shadcn) {
                    search_filter_applied = true;
                }

                // Active source filters (on same line)
                if !self.source_filters.is_empty() {
                    ui.separator();

                    // Mob filter pill
                    if let (Some(mob_type), Some(mob_name)) = (
                        self.source_filters.mob_type,
                        &self.source_filters.mob_name.clone(),
                    ) {
                        // Show the current seasonal name for reskinned sources.
                        let live = (realmhound_core::assets::encounter_variant_types(mob_type)
                            .len()
                            > 1)
                        .then(|| realmhound_core::assets::get_asset_manager().object_name(mob_type))
                        .flatten();
                        let mob_name = live.as_deref().unwrap_or(mob_name);
                        if sprite_renderer.render_filter_pill(
                            ui,
                            mob_type,
                            mob_name,
                            Color32::from_rgb(60, 40, 80),
                        ) {
                            self.source_filters.clear_mob();
                            self.reset_history();
                        }
                    }

                    // Dungeon filter pill
                    if let Some(dungeon) = &self.source_filters.dungeon.clone() {
                        let portal_map = get_dungeon_portal_map();
                        let icon_id = portal_map.get_portal_id(dungeon).unwrap_or(0);
                        let display_name = portal_map.normalize_dungeon_name(dungeon);
                        if sprite_renderer.render_filter_pill(
                            ui,
                            icon_id,
                            &display_name,
                            Color32::from_rgb(40, 50, 70),
                        ) {
                            self.source_filters.clear_dungeon();
                            self.reset_history();
                        }
                    }

                    // Character filter pill
                    if let (Some(char_id), Some(icon_id), Some(char_name)) = (
                        self.source_filters.char_id,
                        self.source_filters.char_icon_id,
                        &self.source_filters.char_name.clone(),
                    ) {
                        let (icon, tex1, tex2) = get_appearance(char_id).unwrap_or((icon_id, 0, 0));
                        if sprite_renderer.render_filter_pill_character(
                            ui,
                            icon,
                            tex1,
                            tex2,
                            char_name,
                            Color32::from_rgb(40, 60, 50),
                        ) {
                            self.source_filters.clear_char();
                            self.reset_history();
                        }
                    }

                    // Item filter pill
                    if let (Some(item_id), Some(item_name)) = (
                        self.source_filters.item_id,
                        &self.source_filters.item_name.clone(),
                    ) {
                        if sprite_renderer.render_filter_pill(
                            ui,
                            item_id,
                            item_name,
                            Color32::from_rgb(70, 50, 40),
                        ) {
                            self.source_filters.clear_item();
                            self.reset_history();
                        }
                    }

                    if shadcn
                        .btn(ui, "Clear")
                        .hover_tip("Clear all filters")
                        .clicked()
                    {
                        self.source_filters.clear();
                        self.search_text.clear();
                        self.reset_history();
                    }
                }

                // Batch-delete action lives at the end of the toolbar (to the right
                // of the search bar), matching Combat History.
                let selected_n = self.selected_for_delete.len();
                if selected_n > 0 {
                    ui.separator();
                    if shadcn
                        .btn(ui, format!("Delete selected ({selected_n})"))
                        .clicked()
                    {
                        self.pending_delete =
                            Some(self.selected_for_delete.iter().cloned().collect());
                    }
                }
            });
        });

        // Apply search filter if needed (must be outside horizontal due to borrow)
        if search_filter_applied {
            self.reset_history();
        }

        // If nothing is visible and there is nothing more to load, show empty state.
        if self.history_drops.is_empty()
            && !self.history_needs_refresh
            && !self.history_slot.is_pending()
            && !self.history_has_more
        {
            ui.vertical_centered(|ui| {
                ui.add_space(50.0);
                if self.source_filters.is_empty() && !prop_active {
                    ui.label(
                        RichText::new("No historical drops")
                            .size(18.0)
                            .color(Color32::GRAY),
                    );
                    ui.add_space(10.0);
                    ui.label("Use 'Refresh' to load drops from the database.");
                } else {
                    ui.label(
                        RichText::new("No drops match filters")
                            .size(18.0)
                            .color(Color32::GRAY),
                    );
                    ui.add_space(10.0);
                    if !self.source_filters.is_empty() && shadcn.btn(ui, "Clear Filters").clicked()
                    {
                        self.source_filters.clear();
                        self.reset_history();
                    }
                }
            });
            return;
        }

        // Collect click actions from rows
        let mut click_action: Option<HistoryClickAction> = None;
        let mut should_load_more = false;
        // Row whose selection checkbox was toggled this frame (applied after scroll).
        let mut toggle_id: Option<i64> = None;

        // Row height: 42.0 content + 2.0 spacing = 44.0 per row
        const ROW_HEIGHT: f32 = 44.0;
        let total_rows = self.history_drops.len() + if self.history_has_more { 1 } else { 0 };

        // PageUp/PageDown scroll a viewport-sized step relative to the last known
        // offset. Only acted on when the pointer is over this panel so it does
        // not fight other scroll areas.
        let mut key_scroll_target: Option<f32> = None;
        if ui.rect_contains_pointer(ui.max_rect()) {
            let (page_up, page_down, home, end) = ui.input(|i| {
                (
                    i.key_pressed(egui::Key::PageUp),
                    i.key_pressed(egui::Key::PageDown),
                    i.key_pressed(egui::Key::Home),
                    i.key_pressed(egui::Key::End),
                )
            });
            if home {
                key_scroll_target = Some(0.0);
            } else if end {
                // Exact bottom offset. Must stay within range: the virtualized
                // show_rows below derives its row indices from the offset, so an
                // out-of-range value would panic on the row slice.
                let max_offset = (total_rows as f32 * ROW_HEIGHT - ui.available_height()).max(0.0);
                key_scroll_target = Some(max_offset);
            } else if page_up || page_down {
                let page = (ui.available_height() - ROW_HEIGHT).max(ROW_HEIGHT);
                let delta = if page_down { page } else { -page };
                key_scroll_target = Some((self.history_scroll_offset + delta).max(0.0));
            }
        }

        // Virtualized scrollable drop list - only renders visible rows
        let mut history_area = ScrollArea::vertical()
            .id_salt("loot_history_list")
            .auto_shrink([false, false]);
        if self.reset_scroll_pending {
            self.reset_scroll_pending = false;
            history_area = history_area.vertical_scroll_offset(0.0);
        } else if let Some(target) = key_scroll_target {
            history_area = history_area.vertical_scroll_offset(target);
        }
        let scroll_output = history_area.show_rows(ui, ROW_HEIGHT, total_rows, |ui, row_range| {
            for row_idx in row_range {
                if row_idx < self.history_drops.len() {
                    let drop = &self.history_drops[row_idx];
                    let id = drop.id;
                    let mut checked = self.selected_for_delete.contains(&id);
                    let was_checked = checked;
                    let has_fight_link = self.fight_links.links.contains_key(&id);

                    if let Some(action) = Self::render_loot_card(
                        ui,
                        drop,
                        sprite_renderer,
                        shadcn,
                        &get_label,
                        &get_appearance,
                        Some(&mut checked),
                        true,
                        has_fight_link,
                        0.0,
                    ) {
                        click_action = Some(action);
                    }
                    if checked != was_checked {
                        toggle_id = Some(id);
                    }
                } else if self.history_has_more {
                    // Loading indicator row
                    ui.add_space(10.0);
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label("Scroll to load more...");
                    });
                    ui.add_space(10.0);
                }
            }
        });

        // Remember the current scroll offset for the next frame's PageUp/Down.
        self.history_scroll_offset = scroll_output.state.offset.y;

        // Check if user has scrolled near the bottom (infinite scroll trigger)
        if self.history_has_more && !self.history_needs_refresh && !self.history_slot.is_pending() {
            let content_height = scroll_output.content_size.y;
            let visible_height = scroll_output.inner_rect.height();
            let scroll_offset = scroll_output.state.offset.y;

            // Trigger load when within 100 pixels of bottom
            let distance_from_bottom = content_height - (scroll_offset + visible_height);
            if distance_from_bottom < 100.0 {
                should_load_more = true;
            }
        }

        // Trigger load more if needed.
        if should_load_more {
            self.history_offset = self.history_drops.len() as i64;
            self.history_needs_refresh = true;
        }

        // Apply row selection toggle collected during the scroll closure.
        if let Some(id) = toggle_id {
            if !self.selected_for_delete.remove(&id) {
                self.selected_for_delete.insert(id);
            }
        }

        // Process click action after scroll area (to avoid borrow issues)
        if let Some(action) = click_action {
            match action {
                HistoryClickAction::FilterMob(mob_type, mob_name) => {
                    self.set_mob_filter(mob_type, mob_name);
                }
                HistoryClickAction::FilterDungeon(dungeon) => {
                    self.set_dungeon_filter(dungeon);
                }
                HistoryClickAction::FilterChar(char_id, char_name, icon_id) => {
                    self.set_char_filter(char_id, char_name, icon_id);
                }
                HistoryClickAction::FilterItem(item_id, item_name) => {
                    self.set_item_filter(item_id, item_name);
                }
                HistoryClickAction::OpenFight(drop_id) => {
                    if let Some(selection) = self.fight_links.links.get(&drop_id).cloned() {
                        self.pending_open_fight = Some(selection);
                    }
                }
            }
        }
    }

    /// Render a single history drop row: [Timestamp] [Fame]f [BagIcon] [MobSprite] [Items...]
    /// Returns Some(action) if user clicked on a filterable icon.
    pub(crate) fn render_history_drop_row<F, G>(
        ui: &mut egui::Ui,
        drop: &LootDropRecord,
        sprite_renderer: &mut SpriteRenderer,
        get_label: F,
        get_appearance: G,
        clickable: bool,
        has_fight_link: bool,
    ) -> Option<HistoryClickAction>
    where
        F: Fn(i32) -> Option<String>,
        G: Fn(i32) -> Option<(i32, u32, u32)>,
    {
        let row_height = 42.0;
        let bag_type = LootBagType::from_id(drop.bag_type);

        // Bag type filtering is now done at the database level

        let mut click_action: Option<HistoryClickAction> = None;

        // `ui` is already a single-line, vertically-centered layout bounded to
        // the card's content rect, so render directly into it. Wrapping in an
        // extra horizontal/min-height layout re-anchored the content and pushed
        // the sprites off-center, so it is intentionally avoided here.

        // Date/time
        ui.label(
            RichText::new(Self::format_date(drop.timestamp))
                .monospace()
                .size(12.0),
        );

        ui.add_space(4.0);

        // Fame at drop time: orange fame sprite followed by the value, in a
        // fixed-width column so the bag and every later column stay aligned
        // across rows regardless of the fame value. Sized to fit a 7-digit
        // fame (e.g. "9,999,999") without pushing the rest of the row.
        const FAME_COL_WIDTH: f32 = 92.0;
        ui.allocate_ui_with_layout(
            egui::vec2(FAME_COL_WIDTH, row_height),
            egui::Layout::left_to_right(egui::Align::Center),
            |ui| {
                ui.set_min_width(FAME_COL_WIDTH);
                ui.spacing_mut().item_spacing.x = 2.0;
                render_fame_icon(ui, sprite_renderer, 13.0, false);
                ui.label(
                    RichText::new(format_fame(drop.fame as i64))
                        .monospace()
                        .size(11.0)
                        .color(Color32::from_rgb(255, 200, 100)),
                );
            },
        );

        ui.add_space(4.0);

        // Draw bag sprite (use raw ID for history since bag_type might be None)
        Self::render_bag_icon_by_id(ui, drop.bag_type, bag_type, sprite_renderer, 38.0);

        ui.add_space(4.0);

        // Character/skin sprite (shows who got the loot) - CLICKABLE
        let custom_label = get_label(drop.char_id);
        let (icon, tex1, tex2) =
            get_appearance(drop.char_id).unwrap_or((drop.icon_id(), drop.tex1, drop.tex2));
        if clickable {
            if let Some((char_id, char_name, icon_id)) = Self::render_character_sprite_clickable(
                ui,
                icon,
                drop.char_id,
                &drop.char_name,
                custom_label.as_deref(),
                drop.exalt_bonus,
                drop.is_seasonal,
                tex1,
                tex2,
                sprite_renderer,
            ) {
                click_action = Some(HistoryClickAction::FilterChar(char_id, char_name, icon_id));
            }
        } else {
            Self::render_character_sprite_impl(
                ui,
                icon,
                drop.char_id,
                &drop.char_name,
                custom_label.as_deref(),
                drop.exalt_bonus,
                drop.is_seasonal,
                tex1,
                tex2,
                sprite_renderer,
                false,
            );
        }

        ui.add_space(4.0);

        // Dungeon portal sprite - CLICKABLE
        if clickable {
            if let Some(dungeon) =
                Self::render_dungeon_sprite_clickable(ui, &drop.dungeon, sprite_renderer)
            {
                click_action = Some(HistoryClickAction::FilterDungeon(dungeon));
            }
        } else {
            Self::render_dungeon_sprite_impl(ui, &drop.dungeon, sprite_renderer, false, 38.0);
        }

        ui.add_space(4.0);

        // Mob sprite (with tooltip for mob name) - CLICKABLE
        // One display variant per encounter (the one dropped most recently), so
        // every row of a seasonally reskinned source shows the same name and
        // sprite whichever variant's id the drop was stored under.
        if clickable {
            if let Some((mob_type, mob_name)) = Self::render_mob_sprite_clickable(
                ui,
                drop.display_object_type,
                &drop.mob_name,
                sprite_renderer,
            ) {
                click_action = Some(HistoryClickAction::FilterMob(mob_type, mob_name));
            }
        } else {
            Self::render_mob_sprite_impl(
                ui,
                drop.display_object_type,
                &drop.mob_name,
                sprite_renderer,
                false,
                38.0,
            );
        }

        ui.add_space(8.0);

        // Items - CLICKABLE
        for item in &drop.items {
            if clickable {
                if let Some((item_id, item_name)) =
                    Self::render_history_item_clickable(ui, item, sprite_renderer)
                {
                    click_action = Some(HistoryClickAction::FilterItem(item_id, item_name));
                }
            } else {
                sprite_renderer.render_item_tile(
                    ui,
                    item.item_id,
                    Some(&item.item_name),
                    &item.parsed_enchant_ids,
                );
            }
        }

        if has_fight_link {
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.add_space(4.0);
                if ui
                    .button(RichText::new("⚔ View fight details").size(12.0))
                    .clicked()
                {
                    click_action = Some(HistoryClickAction::OpenFight(drop.id));
                }
            });
        }

        click_action
    }

    /// Render a compact loot row for the Combat History detail: bag sprite plus
    /// its item tiles only, dropping the date, fame, character, dungeon, and mob
    /// columns used by the full history row.
    /// Render a compact bag: one bag sprite followed by all its items at gear
    /// size. `items` may span several same-tier drops merged into one bag (an
    /// 8-slot overflow of a single drop is shown as a single bag).
    pub(crate) fn render_compact_bag(
        ui: &mut egui::Ui,
        bag_type_id: i32,
        items: &[&LootItemRecord],
        sprite_renderer: &mut SpriteRenderer,
    ) {
        const COMPACT_SIZE: f32 = 20.0;
        let bag_type = LootBagType::from_id(bag_type_id);
        Self::render_bag_icon_by_id(ui, bag_type_id, bag_type, sprite_renderer, COMPACT_SIZE);
        ui.add_space(4.0);
        for item in items {
            sprite_renderer.render_item_sprite_with_enchants_native(
                ui,
                item.item_id,
                &item.parsed_enchant_ids,
                COMPACT_SIZE,
            );
        }
    }

    /// Compact drop row for the Live Loot overlay: bag, dungeon and source icons,
    /// then whatever `items` draws.
    pub(crate) fn render_compact_drop_row(
        ui: &mut egui::Ui,
        drop: &LootDropRecord,
        sprite_renderer: &mut SpriteRenderer,
        size: f32,
        row_height: f32,
        items: impl FnOnce(&mut egui::Ui, &mut SpriteRenderer),
    ) {
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing.x = 2.0;
            let spacing = ui.spacing().item_spacing.x;
            let band = egui::vec2(size * 3.0 + spacing * 2.0, row_height.max(size));
            ui.allocate_ui_with_layout(
                band,
                egui::Layout::left_to_right(egui::Align::Center),
                |ui| {
                    ui.set_min_height(band.y);
                    let bag_type = LootBagType::from_id(drop.bag_type);
                    Self::render_bag_icon_by_id(ui, drop.bag_type, bag_type, sprite_renderer, size);
                    Self::render_dungeon_sprite_impl(
                        ui,
                        &drop.dungeon,
                        sprite_renderer,
                        false,
                        size,
                    );
                    Self::render_mob_sprite_impl(
                        ui,
                        drop.display_object_type,
                        &drop.mob_name,
                        sprite_renderer,
                        false,
                        size,
                    );
                },
            );
            items(ui, sprite_renderer);
        });
    }

    /// Render a full loot card (background, optional select checkbox, drop row,
    /// hover border) shared by Loot History and the Live Feed. Pass
    /// `selection = Some(&mut checked)` to show the delete checkbox (History) or
    /// `None` to omit it (Live Feed). `clickable` enables click-to-filter on the
    /// sprites (History only). `left_bleed` extends the card's left edge outward
    /// so its border lines up with sibling rows that draw a `StrokeKind::Outside`
    /// outline (Live Feed dungeon/boss rows); pass `0.0` for Loot History.
    /// Returns the click-to-filter action, if any.
    pub(crate) fn render_loot_card<F, G>(
        ui: &mut egui::Ui,
        drop: &LootDropRecord,
        sprite_renderer: &mut SpriteRenderer,
        shadcn: &crate::shadcn_ui::Shadcn,
        get_label: F,
        get_appearance: G,
        selection: Option<&mut bool>,
        clickable: bool,
        has_fight_link: bool,
        left_bleed: f32,
    ) -> Option<HistoryClickAction>
    where
        F: Fn(i32) -> Option<String>,
        G: Fn(i32) -> Option<(i32, u32, u32)>,
    {
        const ROW_HEIGHT: f32 = 44.0;
        let full_width = ui.available_width();
        let (alloc_rect, _) = ui.allocate_exact_size(
            egui::vec2(full_width, ROW_HEIGHT - 2.0),
            egui::Sense::hover(),
        );
        // Content stays anchored to the allocated rect; only the drawn box may
        // extend left so its border aligns with outlined sibling rows.
        let card_rect =
            egui::Rect::from_min_max(alloc_rect.min - egui::vec2(left_bleed, 0.0), alloc_rect.max);
        if !ui.is_rect_visible(card_rect) {
            return None;
        }
        let hovered = ui.rect_contains_pointer(card_rect);
        ui.painter()
            .rect_filled(card_rect, 6.0, shadcn.secondary_header_fill());
        let content_rect = egui::Rect::from_min_max(
            alloc_rect.min + egui::vec2(8.0, 0.0),
            alloc_rect.max - egui::vec2(8.0, 0.0),
        );
        let mut cui = ui.new_child(
            egui::UiBuilder::new()
                .max_rect(content_rect)
                .layout(egui::Layout::left_to_right(egui::Align::Center)),
        );
        let cui = &mut cui;
        if let Some(selected) = selection {
            cui.checkbox(selected, "");
            cui.add_space(4.0);
        }
        let action = Self::render_history_drop_row(
            cui,
            drop,
            sprite_renderer,
            get_label,
            get_appearance,
            clickable,
            has_fight_link,
        );
        if hovered {
            ui.painter().rect_stroke(
                card_rect,
                6.0,
                egui::Stroke::new(1.5_f32, Color32::from_rgb(90, 130, 170)),
                egui::StrokeKind::Inside,
            );
        }
        action
    }

    /// Render a history item (from LootItemRecord) - clickable to filter by item.
    /// Returns Some((item_id, item_name)) if clicked.
    fn render_history_item_clickable(
        ui: &mut egui::Ui,
        item: &realmhound_core::loot::LootItemRecord,
        sprite_renderer: &mut SpriteRenderer,
    ) -> Option<(i32, String)> {
        // Use pre-parsed enchant IDs (parsed once on DB load, not every frame)
        let response = sprite_renderer.render_item_tile_clickable(
            ui,
            item.item_id,
            Some(&item.item_name),
            &item.parsed_enchant_ids,
        );

        if response.clicked() {
            Some((item.item_id, item.item_name.clone()))
        } else {
            None
        }
    }

    fn apply_history_result(&mut self, result: HistoryLoadResult) {
        let limit = 100usize;
        self.history_has_more = result.drops.len() == limit;
        if result.offset == 0 {
            self.history_total_count = result.total_count;
            self.history_white_count = 0;
            self.history_orange_count = 0;
            self.history_red_count = 0;
        }
        for drop in &result.drops {
            if let Some(bag) = LootBagType::from_id(drop.bag_type) {
                self.history_white_count += usize::from(bag.is_white());
                self.history_orange_count += usize::from(bag.is_orange());
                self.history_red_count += usize::from(bag.is_red());
            }
        }
        if result.offset == 0 {
            self.fight_links.reset();
            self.history_drops = result.drops;
        } else {
            self.history_drops.extend(result.drops);
        }
        self.history_retry_at = None;
    }

    /// Poll an in-flight batch delete regardless of which tab is active.
    /// Returns `true` when a delete succeeded and callers should bump `data_revs.loot`.
    pub fn poll_delete_completion(&mut self) -> bool {
        if let Some(result) = self.delete_slot.poll() {
            match result {
                Ok(_) => {
                    self.selected_for_delete.clear();
                    self.reset_history();
                    self.invalidate_autocomplete_cache();
                    return true;
                }
                Err(e) => tracing::warn!("[LOOT] batch delete failed: {}", e),
            }
        }
        false
    }

    fn poll_background_tasks(&mut self, ctx: &egui::Context) {
        if let Some(result) = self.history_slot.poll() {
            match result {
                Ok(data) => self.apply_history_result(data),
                Err(e) => {
                    tracing::error!("[LOOT] Failed to load history: {}", e);
                    self.history_needs_refresh = true;
                    let retry_at = Instant::now() + LOOT_ASYNC_RETRY_DELAY;
                    self.history_retry_at = Some(retry_at);
                    ctx.request_repaint_after(LOOT_ASYNC_RETRY_DELAY);
                }
            }
        }
        if let Some(result) = self.autocomplete_slot.poll() {
            match result {
                Ok(data) => {
                    self.autocomplete_cache.dungeons = data.dungeons;
                    self.autocomplete_cache.mobs = data.mobs;
                    self.autocomplete_cache.items = data.items;
                    self.autocomplete_cache.loaded = true;
                    self.autocomplete_retry_at = None;
                }
                Err(e) => {
                    tracing::error!("[LOOT] Failed to load autocomplete: {}", e);
                    let retry_at = Instant::now() + LOOT_ASYNC_RETRY_DELAY;
                    self.autocomplete_retry_at = Some(retry_at);
                    ctx.request_repaint_after(LOOT_ASYNC_RETRY_DELAY);
                }
            }
        }
        if self.poll_delete_completion() {
            self.pending_loot_mutated = true;
        }
    }

    fn schedule_history_load(&mut self, db: &LootDatabase, ctx: &egui::Context) {
        if !self.history_needs_refresh {
            return;
        }
        if self.loot_db_path.as_os_str().is_empty() {
            self.load_history(db);
            return;
        }
        if let Some(retry_at) = self.history_retry_at {
            let now = Instant::now();
            if retry_at > now {
                ctx.request_repaint_after(retry_at.saturating_duration_since(now));
                return;
            }
            self.history_retry_at = None;
        }
        if self.sql_prop_filters != Some(self.prop_filters) {
            self.prop_filters.apply_to_source(&mut self.source_filters);
            self.sql_prop_filters = Some(self.prop_filters);
        }
        let (start, end) = self.history_date_filter.range_millis();
        let filters = self.source_filters.clone();
        let offset = self.history_offset;
        let path = self.loot_db_path.clone();
        // Clear before spawn so subsequent frames don't re-spawn and livelock.
        self.history_needs_refresh = false;
        self.history_slot
            .spawn("loot-history-load", ctx.clone(), move || {
                let reader = LootDatabase::open_reader_at(&path)
                    .map_err(|e| format!("open loot reader failed: {e}"))?;
                let total_count = if offset == 0 {
                    Some(
                        reader
                            .count_drops_filtered(start, end, &filters)
                            .map_err(|e| format!("count_drops_filtered failed: {e}"))?,
                    )
                } else {
                    None
                };
                let drops = reader
                    .get_drops_filtered(start, end, &filters, offset, 100)
                    .map_err(|e| format!("get_drops_filtered failed: {e}"))?;
                Ok(HistoryLoadResult {
                    offset,
                    total_count,
                    drops,
                })
            });
    }

    fn schedule_autocomplete_load(&mut self, db: &LootDatabase, ctx: &egui::Context) {
        if self.autocomplete_cache.loaded || self.autocomplete_slot.is_pending() {
            return;
        }
        if self.loot_db_path.as_os_str().is_empty() {
            self.load_autocomplete_cache(db);
            return;
        }
        if let Some(retry_at) = self.autocomplete_retry_at {
            let now = Instant::now();
            if retry_at > now {
                ctx.request_repaint_after(retry_at.saturating_duration_since(now));
                return;
            }
            self.autocomplete_retry_at = None;
        }
        let path = self.loot_db_path.clone();
        self.autocomplete_slot
            .spawn("loot-autocomplete-load", ctx.clone(), move || {
                let reader = LootDatabase::open_reader_at(&path)
                    .map_err(|e| format!("open loot reader failed: {e}"))?;
                let dungeons = reader
                    .get_distinct_dungeons()
                    .map_err(|e| format!("get_distinct_dungeons failed: {e}"))?;
                let mobs = reader
                    .get_distinct_mobs()
                    .map_err(|e| format!("get_distinct_mobs failed: {e}"))?;
                let items = reader
                    .get_distinct_items()
                    .map_err(|e| format!("get_distinct_items failed: {e}"))?;
                Ok(AutocompleteLoadResult {
                    dungeons,
                    mobs,
                    items,
                })
            });
    }

    /// Load history drops from database synchronously (used by tests and fallback).
    pub fn load_history(&mut self, db: &LootDatabase) {
        if !self.history_needs_refresh {
            return;
        }

        if self.sql_prop_filters != Some(self.prop_filters) {
            self.prop_filters.apply_to_source(&mut self.source_filters);
            self.sql_prop_filters = Some(self.prop_filters);
        }
        let (start, end) = self.history_date_filter.range_millis();
        let limit = 100i64;

        // When loading first page, also get total count for display
        let total_count = if self.history_offset == 0 {
            match db.count_drops_filtered(start, end, &self.source_filters) {
                Ok(count) => Some(count),
                Err(e) => {
                    tracing::error!("[LOOT] Failed to count history: {}", e);
                    None
                }
            }
        } else {
            None
        };

        // Use filtered query with source filters
        match db.get_drops_filtered(start, end, &self.source_filters, self.history_offset, limit) {
            Ok(drops) => {
                self.apply_history_result(HistoryLoadResult {
                    offset: self.history_offset,
                    total_count,
                    drops,
                });
                self.history_needs_refresh = false;
            }
            Err(e) => {
                tracing::error!("[LOOT] Failed to load history: {}", e);
            }
        }
    }

    /// Reset history state for a fresh load (when filters change).
    fn reset_history(&mut self) {
        self.history_slot.cancel();
        self.history_retry_at = None;
        self.history_offset = 0;
        self.history_drops.clear();
        self.fight_links.reset();
        self.history_total_count = None;
        self.history_has_more = false;
        self.history_needs_refresh = true;
        self.history_white_count = 0;
        self.history_orange_count = 0;
        self.history_red_count = 0;
    }

    /// Confirm modal + execution for batch-deleting selected drops.
    fn render_delete_confirm(&mut self, ui: &mut egui::Ui, shadcn: &crate::shadcn_ui::Shadcn) {
        let Some(ids) = self.pending_delete.clone() else {
            return;
        };

        let mut do_confirm = false;
        let mut do_cancel = false;
        egui::Window::new("Delete selected drops")
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, egui::vec2(0.0, 0.0))
            .show(ui.ctx(), |ui| {
                ui.set_width(300.0);
                ui.add_space(4.0);
                ui.label(format!(
                    "Permanently delete {} selected drop(s)?",
                    ids.len()
                ));
                ui.add_space(14.0);
                let gap = 8.0;
                let bw = ((ui.available_width() - gap) / 2.0).max(80.0);
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = gap;
                    if shadcn.button_min_width(ui, "Cancel", bw).clicked() {
                        do_cancel = true;
                    }
                    if shadcn
                        .button_destructive_min_width(ui, "Delete", true, bw)
                        .clicked()
                    {
                        do_confirm = true;
                    }
                });
            });

        if do_cancel {
            self.pending_delete = None;
            return;
        }
        if !do_confirm || self.delete_slot.is_pending() {
            return;
        }
        self.pending_delete = None;

        if !self.loot_db_path.as_os_str().is_empty() {
            let loot_path = self.loot_db_path.clone();
            let combat_path = self.combat_db_path.clone();
            self.delete_slot
                .spawn("loot-delete-drops", ui.ctx().clone(), move || {
                    let mut writer = LootDatabase::open_writer(&loot_path, Some(&combat_path))
                        .map_err(|e| format!("open writer for batch delete failed: {e}"))?;
                    writer
                        .delete_drops(&ids)
                        .map_err(|e| format!("batch delete failed: {e}"))
                });
            return;
        }

        match LootDatabase::open_writer(&self.loot_db_path, Some(&self.combat_db_path)) {
            Ok(mut writer) => match writer.delete_drops(&ids) {
                Ok(_) => {
                    self.selected_for_delete.clear();
                    self.reset_history();
                    self.invalidate_autocomplete_cache();
                    self.pending_loot_mutated = true;
                }
                Err(e) => tracing::warn!("[LOOT] batch delete failed: {}", e),
            },
            Err(e) => tracing::warn!("[LOOT] open writer for batch delete failed: {}", e),
        }
    }

    /// Set mob filter and trigger refresh.
    pub fn set_mob_filter(&mut self, mob_type: i32, mob_name: String) {
        self.source_filters.set_mob(mob_type, mob_name);
        self.reset_history();
    }

    /// Set dungeon filter and trigger refresh.
    pub fn set_dungeon_filter(&mut self, dungeon: String) {
        self.source_filters.set_dungeon(dungeon);
        self.reset_history();
    }

    /// Set character filter and trigger refresh.
    pub fn set_char_filter(&mut self, char_id: i32, char_name: String, icon_id: i32) {
        self.source_filters.set_char(char_id, char_name, icon_id);
        self.reset_history();
    }

    /// Set character filter exclusively - clears all other source filters first.
    /// Used when navigating from the Characters panel to view loot for a specific character.
    pub fn set_char_filter_exclusive(&mut self, char_id: i32, char_name: String, icon_id: i32) {
        // Clear all source filters (preserves bag_types)
        self.source_filters.clear();
        // Set only the character filter
        self.source_filters.set_char(char_id, char_name, icon_id);
        self.reset_history();
    }

    /// Set item filter and trigger refresh.
    pub fn set_item_filter(&mut self, item_id: i32, item_name: String) {
        self.source_filters.set_item(item_id, item_name);
        self.reset_history();
    }

    /// Load autocomplete cache from database (call once when opening search).
    pub fn load_autocomplete_cache(&mut self, db: &LootDatabase) {
        if self.autocomplete_cache.loaded {
            return;
        }

        // Load dungeons
        if let Ok(dungeons) = db.get_distinct_dungeons() {
            self.autocomplete_cache.dungeons = dungeons;
        }

        // Load mobs
        if let Ok(mobs) = db.get_distinct_mobs() {
            self.autocomplete_cache.mobs = mobs;
        }

        // Load items
        if let Ok(items) = db.get_distinct_items() {
            self.autocomplete_cache.items = items;
        }

        self.autocomplete_cache.loaded = true;
    }

    /// Invalidate autocomplete cache (call after new drops are recorded).
    pub fn invalidate_autocomplete_cache(&mut self) {
        self.autocomplete_slot.cancel();
        self.autocomplete_retry_at = None;
        self.autocomplete_cache.loaded = false;
    }

    /// Mark the history view as needing a refresh (call after new drops are
    /// recorded so the next render re-queries the database).
    pub fn mark_history_dirty(&mut self) {
        self.history_needs_refresh = true;
    }

    /// Render search bar with autocomplete suggestions.
    /// Returns true if a filter was applied.
    fn render_search_bar(
        &mut self,
        ui: &mut egui::Ui,
        sprite_renderer: &mut SpriteRenderer,
        shadcn: &crate::shadcn_ui::Shadcn,
    ) -> bool {
        let mut filter_applied = false;

        // Reset selection when search text changes
        if self.search_text != self.search_prev_text {
            self.search_selected_index = None;
            self.search_prev_text = self.search_text.clone();
        }

        ui.label("🔍");

        // Search text input
        let response = ui.add(
            egui::TextEdit::singleline(&mut self.search_text)
                .id_source("loot_search_box")
                .desired_width(230.0)
                .hint_text("Search item, boss or dungeon..."),
        );

        // Live-filter the drops list by free text as the user types,
        // mirroring Combat History. Selecting a suggestion still applies a
        // precise source chip below.
        if response.changed() {
            let trimmed = self.search_text.trim();
            self.source_filters.search_text = if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_string())
            };
            filter_applied = true;
        }

        // Check if Enter was pressed to submit (TextEdit loses focus on Enter)
        let enter_pressed = response.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));

        // Open popup when focused and has text
        if response.has_focus() && !self.search_text.is_empty() {
            self.search_popup_open = true;
        }

        // Clear button
        if !self.search_text.is_empty() && shadcn.btn(ui, "×").clicked() {
            self.search_text.clear();
            self.search_popup_open = false;
            self.search_selected_index = None;
            self.source_filters.search_text = None;
            filter_applied = true;
        }

        // Build flat list of search results for keyboard navigation
        let search_lower = self.search_text.to_lowercase();
        let mut results: Vec<SearchResult> = Vec::new();

        if !self.search_text.is_empty() {
            // Collect dungeon matches
            let portal_map = get_dungeon_portal_map();
            for dungeon in self
                .autocomplete_cache
                .dungeons
                .iter()
                .filter(|d| d.to_lowercase().contains(&search_lower))
                .take(5)
            {
                let icon_id = portal_map.get_portal_id(dungeon).unwrap_or(0);
                let display_name = portal_map.normalize_dungeon_name(dungeon);
                results.push(SearchResult::Dungeon {
                    name: dungeon.clone(),
                    icon_id,
                    display_name,
                });
            }

            // Names of reskinned sources matching the query under *either* their
            // base or seasonal name, so searching "Grand Sphinx" surfaces the
            // "Withered Sphinx" tag and vice versa.
            let alias_matches: Vec<String> =
                realmhound_core::assets::encounter_alias_names_matching(&self.search_text);
            // Collect enemy matches
            for (mob_type, mob_name) in self
                .autocomplete_cache
                .mobs
                .iter()
                .filter(|(_, name)| {
                    name.to_lowercase().contains(&search_lower)
                        || alias_matches.iter().any(|a| a.eq_ignore_ascii_case(name))
                })
                .take(5)
            {
                results.push(SearchResult::Enemy {
                    mob_type: *mob_type,
                    name: mob_name.clone(),
                });
            }

            // Collect item matches
            for (item_id, item_name) in self
                .autocomplete_cache
                .items
                .iter()
                .filter(|(_, name)| name.to_lowercase().contains(&search_lower))
                .take(10)
            {
                results.push(SearchResult::Item {
                    item_id: *item_id,
                    name: item_name.clone(),
                });
            }
        }

        let total_results = results.len();

        // Handle Enter key when TextEdit loses focus (singleline submits on Enter)
        if enter_pressed && self.search_popup_open && total_results > 0 {
            // Apply selected result, or first result if none selected
            let idx = self.search_selected_index.unwrap_or(0);
            if let Some(result) = results.get(idx) {
                match result {
                    SearchResult::Dungeon { name, .. } => {
                        self.source_filters.set_dungeon(name.clone());
                    }
                    SearchResult::Enemy { mob_type, name } => {
                        self.source_filters.set_mob(*mob_type, name.clone());
                    }
                    SearchResult::Item { item_id, name } => {
                        self.source_filters.set_item(*item_id, name.clone());
                    }
                }
                self.search_text.clear();
                self.search_popup_open = false;
                self.search_selected_index = None;
                self.source_filters.search_text = None;
                filter_applied = true;
            }
        }

        // Handle keyboard navigation when popup is open and text field has focus
        if self.search_popup_open && response.has_focus() && total_results > 0 {
            let key_down = ui.input(|i| i.key_pressed(egui::Key::ArrowDown));
            let key_up = ui.input(|i| i.key_pressed(egui::Key::ArrowUp));
            let key_escape = ui.input(|i| i.key_pressed(egui::Key::Escape));

            if key_escape {
                self.search_popup_open = false;
                self.search_selected_index = None;
            } else if key_down {
                self.search_selected_index = Some(match self.search_selected_index {
                    None => 0,
                    Some(i) => (i + 1).min(total_results - 1),
                });
            } else if key_up {
                self.search_selected_index = match self.search_selected_index {
                    None => None,
                    Some(0) => None,
                    Some(i) => Some(i - 1),
                };
            }
        }

        // Render autocomplete popup below the text input
        if self.search_popup_open && !self.search_text.is_empty() {
            let popup_id = ui.make_persistent_id("search_popup");
            let popup_pos = response.rect.left_bottom() + egui::vec2(0.0, 2.0);

            egui::Area::new(popup_id)
                .fixed_pos(popup_pos)
                .order(egui::Order::Foreground)
                .show(ui.ctx(), |ui| {
                    egui::Frame::popup(ui.style()).show(ui, |ui| {
                        ui.set_min_width(250.0);
                        ui.set_max_height(300.0);

                        egui::ScrollArea::vertical()
                            .max_height(280.0)
                            .show(ui, |ui| {
                                if results.is_empty() {
                                    ui.label(
                                        RichText::new("No matches found")
                                            .italics()
                                            .color(Color32::GRAY),
                                    );
                                } else {
                                    let mut current_idx = 0usize;
                                    let mut last_category: Option<&str> = None;

                                    for result in &results {
                                        // Show category header when switching types
                                        let category = match result {
                                            SearchResult::Dungeon { .. } => "Dungeons",
                                            SearchResult::Enemy { .. } => "Enemies",
                                            SearchResult::Item { .. } => "Items",
                                        };
                                        if last_category != Some(category) {
                                            if last_category.is_some() {
                                                ui.add_space(4.0);
                                            }
                                            ui.label(
                                                RichText::new(category)
                                                    .small()
                                                    .color(Color32::GRAY),
                                            );
                                            last_category = Some(category);
                                        }

                                        let is_selected =
                                            self.search_selected_index == Some(current_idx);

                                        let (icon_id, display_text) = match result {
                                            SearchResult::Dungeon {
                                                icon_id,
                                                display_name,
                                                ..
                                            } => (*icon_id, display_name.as_str()),
                                            SearchResult::Enemy { mob_type, name } => {
                                                (*mob_type, name.as_str())
                                            }
                                            SearchResult::Item { item_id, name } => {
                                                (*item_id, name.as_str())
                                            }
                                        };

                                        ui.horizontal(|ui| {
                                            // Small sprite
                                            let (rect, _) = ui.allocate_exact_size(
                                                egui::vec2(20.0, 20.0),
                                                egui::Sense::hover(),
                                            );
                                            if icon_id > 0 {
                                                // Fit oversized boss/portal art (e.g. Ancient
                                                // Kaiju, Oryx the Mad God 3) to the row box,
                                                // matching the active filter pill. Gear
                                                // items keep crisp integer scaling.
                                                if matches!(result, SearchResult::Item { .. }) {
                                                    if !sprite_renderer
                                                        .draw_outlined_sprite_in_rect(
                                                            ui, icon_id, rect,
                                                        )
                                                    {
                                                        sprite_renderer
                                                            .draw_sprite_in_rect(ui, icon_id, rect);
                                                    }
                                                } else {
                                                    sprite_renderer
                                                        .draw_outlined_sprite_in_rect_filled(
                                                            ui, icon_id, rect,
                                                        );
                                                }
                                            }

                                            // Selectable label with highlight for keyboard selection
                                            let label_response = ui.add(
                                                egui::Button::new(display_text)
                                                    .selected(is_selected),
                                            );

                                            // Scroll to selected item when using keyboard navigation
                                            if is_selected {
                                                label_response
                                                    .scroll_to_me(Some(egui::Align::Center));
                                            }

                                            if label_response.clicked() {
                                                match result {
                                                    SearchResult::Dungeon { name, .. } => {
                                                        self.source_filters
                                                            .set_dungeon(name.clone());
                                                    }
                                                    SearchResult::Enemy { mob_type, name } => {
                                                        self.source_filters
                                                            .set_mob(*mob_type, name.clone());
                                                    }
                                                    SearchResult::Item { item_id, name } => {
                                                        self.source_filters
                                                            .set_item(*item_id, name.clone());
                                                    }
                                                }
                                                self.search_text.clear();
                                                self.search_popup_open = false;
                                                self.search_selected_index = None;
                                                self.source_filters.search_text = None;
                                                filter_applied = true;
                                            }
                                        });

                                        current_idx += 1;
                                    }
                                }
                            });
                    });
                });

            // Close popup when clicking outside
            if ui.input(|i| i.pointer.any_click()) && !response.has_focus() {
                self.search_popup_open = false;
                self.search_selected_index = None;
            }
        }

        filter_applied
    }
}

impl Panel for LootPanel {
    fn show(&mut self, ui: &mut egui::Ui, ctx: &mut PanelContext) -> Vec<AppAction> {
        self.poll_background_tasks(ui.ctx());
        // Preload history; only load autocomplete lazily when search is open/active.
        if let Some(db) = ctx.loot_database {
            self.schedule_history_load(db, ui.ctx());
            if self.search_popup_open || !self.search_text.is_empty() {
                self.schedule_autocomplete_load(db, ui.ctx());
            }
        }
        if ctx.combat_database.is_some() {
            self.fight_links.refresh(
                &self.history_drops,
                ctx.data_revs.combat,
                &self.combat_db_path,
                ui.ctx(),
            );
        }

        let labels = ctx.labels;
        let account_data = ctx.account_data;
        let get_label = |char_id: i32| -> Option<String> { labels.get(&char_id).cloned() };
        let get_appearance = |char_id: i32| -> Option<(i32, u32, u32)> {
            crate::panels::character_appearance(account_data, char_id)
        };
        let mut actions = Vec::new();
        if self.render(
            ui,
            ctx.sprite_renderer,
            get_label,
            get_appearance,
            ctx.shadcn,
        ) {
            actions.push(AppAction::SaveLootSettings);
        }
        if let Some(selection) = self.pending_open_fight.take() {
            actions.push(AppAction::OpenFight { selection });
        }
        if std::mem::take(&mut self.pending_loot_mutated) {
            actions.push(AppAction::LootDbMutated);
        }
        actions
    }
}

#[cfg(test)]
mod property_history_tests {
    use super::*;
    use realmhound_core::loot::{NewLootDrop, NewLootItem, PlayerStateTracker};

    #[test]
    fn reopening_history_reloads_new_drops_without_appending_cached_pages() {
        let mut db = LootDatabase::open_in_memory().unwrap();
        let mut player = PlayerStateTracker::new();
        player.on_create_success(1, 1);
        player.on_new_map("Realm", 1);
        let mut drop = NewLootDrop {
            timestamp: 61_000,
            player: player.capture_snapshot().unwrap(),
            bag_type: LootBagType::White,
            mob_type: 8200,
            mob_name: String::new(),
            items: Vec::new(),
        };
        for _ in 0..101 {
            db.insert_loot_drop(&drop).unwrap();
        }
        let mut panel = LootPanel::default();
        panel.load_history(&db);
        panel.history_offset = 100;
        panel.history_needs_refresh = true;
        panel.load_history(&db);
        assert_eq!(panel.history_drops.len(), 101);

        drop.timestamp = 90_000;
        let new_id = db.insert_loot_drop(&drop).unwrap();
        panel.load_history(&db);
        assert_eq!(panel.history_total_count, Some(101));
        panel.reset_scroll();
        panel.load_history(&db);
        assert_eq!(panel.history_total_count, Some(102));
        assert_eq!(panel.history_drops.len(), 100);
        assert_eq!(panel.history_drops[0].id, new_id);
    }

    #[test]
    fn property_pages_counts_and_resets_use_matching_bags_only() {
        let mut db = LootDatabase::open_in_memory().unwrap();
        let mut player = PlayerStateTracker::new();
        player.on_create_success(1, 1);
        player.on_new_map("Realm", 1);
        let mut expected = Vec::new();
        for n in 0..2_101 {
            let matching = n % 10 == 0;
            let id = db
                .insert_loot_drop(&NewLootDrop {
                    timestamp: 1_000,
                    player: player.capture_snapshot().unwrap(),
                    bag_type: if matching {
                        LootBagType::White
                    } else {
                        LootBagType::Orange
                    },
                    mob_type: 100,
                    mob_name: String::new(),
                    items: vec![NewLootItem {
                        slot: 0,
                        item_id: 999_999,
                        item_name: "Synthetic item".to_string(),
                        enchant_ids: if matching {
                            vec![1, 2, 3, 4, 5]
                        } else {
                            Vec::new()
                        },
                    }],
                })
                .unwrap();
            if matching {
                expected.push(id);
            }
        }
        expected.reverse();
        let mut panel = LootPanel {
            prop_filters: PropertyFilters {
                r_none: false,
                r_uncommon: false,
                r_rare: false,
                r_legendary: false,
                ..Default::default()
            },
            ..Default::default()
        };
        panel.load_history(&db);
        assert_eq!(panel.history_total_count, Some(211));
        assert_eq!(panel.history_drops.len(), 100);
        assert_eq!(panel.history_white_count, 100);
        assert_eq!(panel.history_orange_count, 0);
        assert!(panel.history_has_more);
        let property_ids = panel.source_filters.property_item_ids.clone();
        panel.history_offset = 100;
        panel.history_needs_refresh = true;
        panel.load_history(&db);
        assert_eq!(panel.history_drops.len(), 200);
        assert_eq!(panel.history_white_count, 200);
        assert_eq!(panel.source_filters.property_item_ids, property_ids);
        panel.history_offset = 200;
        panel.history_needs_refresh = true;
        panel.load_history(&db);
        assert!(!panel.history_has_more);
        assert_eq!(panel.history_white_count, 211);
        assert_eq!(
            panel.history_drops.iter().map(|d| d.id).collect::<Vec<_>>(),
            expected
        );

        panel.source_filters.clear();
        panel.reset_history();
        assert!(!panel.history_has_more);
        panel.load_history(&db);
        assert_eq!(panel.history_total_count, Some(211));
        assert_eq!(panel.history_white_count, 100);

        panel.prop_filters = PropertyFilters::default();
        panel.reset_history();
        panel.load_history(&db);
        assert_eq!(panel.history_total_count, Some(2_101));
        assert_eq!(panel.history_white_count, 10);
        assert_eq!(panel.history_orange_count, 90);
        assert!(panel.source_filters.property_rarities.is_none());
    }
}

#[cfg(test)]
mod fight_link_tests {
    use super::*;
    use realmhound_core::combat::CompletedFight;

    fn drop_record(id: i64) -> LootDropRecord {
        LootDropRecord {
            id,
            timestamp: 61_000,
            dungeon: "Realm".to_string(),
            map_seed: 1,
            char_id: 1,
            char_name: String::new(),
            class_id: 768,
            skin_id: 0,
            tex1: 0,
            tex2: 0,
            fame: 0,
            is_seasonal: false,
            exalt_bonus: 0,
            loot_drop_active: false,
            loot_tier_active: false,
            bag_type: 7,
            mob_type: 8200,
            display_object_type: 8200,
            mob_name: String::new(),
            items: Vec::new(),
        }
    }

    fn fight(killed: bool) -> CompletedFight {
        CompletedFight {
            started_at: 1_000,
            ended_at: 61_000,
            dungeon: "Realm".to_string(),
            dungeon_entered_at: None,
            dungeon_modifiers: Vec::new(),
            map_seed: 1,
            boss_object_type: 8200,
            boss_name: String::new(),
            boss_max_hp: 100_000,
            boss_start_hp: 100_000,
            local_object_id: 1,
            local_char_id: 1,
            killed,
            reached_zero: killed,
            joined_late: false,
            encounter_id: None,
            encounter_run_id: None,
            local_close_calls: 0,
            aux_member_count: None,
            spirits: 0,
            boss_uptime_ms: 0,
            leisurely: false,
            petless: false,
            spectral_hm: false,
            shatters_hm: false,
            boosts: Vec::new(),
            abilities: Vec::new(),
            participants: Vec::new(),
        }
    }

    fn settle(
        cache: &mut FightLinkCache,
        drops: &[LootDropRecord],
        reader: &CombatDatabase,
        path: &Path,
        ctx: &egui::Context,
    ) -> Vec<usize> {
        let deadline = Instant::now() + StdDuration::from_secs(10);
        let mut starts = Vec::new();
        loop {
            cache.refresh(drops, reader.data_version().unwrap_or(0) as u64, path, ctx);
            assert!(
                cache.retry_at.is_none(),
                "unexpected background query failure"
            );
            if let Some(pending) = &cache.pending {
                if starts.last() != Some(&pending.start) {
                    starts.push(pending.start);
                }
            } else if cache.resolved == drops.len() {
                return starts;
            }
            assert!(
                Instant::now() < deadline,
                "fight-link batch did not complete"
            );
            std::thread::sleep(StdDuration::from_millis(1));
        }
    }

    #[test]
    fn pagination_resolves_only_new_drops_and_caches_misses() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("combat.db");
        let mut writer = CombatDatabase::open_writer(&path).unwrap();
        let id = writer.insert_fight(&fight(true)).unwrap();
        let reader = CombatDatabase::open_reader_at(&path).unwrap();
        let ctx = egui::Context::default();
        let mut cache = FightLinkCache::default();
        let mut drops = Vec::new();
        let mut starts = Vec::new();
        let started = Instant::now();

        for page in 0..20 {
            drops.extend((page * 100 + 1..=page * 100 + 100).map(drop_record));
            drops.last_mut().unwrap().map_seed = 999;
            starts.extend(settle(&mut cache, &drops, &reader, &path, &ctx));
            assert_eq!(cache.resolved, drops.len());
            assert_eq!(cache.links.get(&1), Some(&FightSelection::Single(id)));
        }
        assert_eq!(starts, (0..2_000).step_by(100).collect::<Vec<_>>());
        assert_eq!(cache.links.len(), 1_980);
        assert!(!cache.links.contains_key(&100));
        let generation = cache.generation;
        assert!(settle(&mut cache, &drops, &reader, &path, &ctx).is_empty());
        assert_eq!(cache.generation, generation);
        println!(
            "Resolved {} drops in {} background batches: {:?}",
            cache.resolved,
            starts.len(),
            started.elapsed()
        );
    }

    #[test]
    fn history_loading_preserves_links_on_append_and_resets_on_replacement() {
        use realmhound_core::loot::{NewLootDrop, PlayerStateTracker};

        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("combat.db");
        let mut writer = CombatDatabase::open_writer(&path).unwrap();
        writer.insert_fight(&fight(true)).unwrap();
        let reader = CombatDatabase::open_reader_at(&path).unwrap();
        let mut loot = LootDatabase::open_in_memory().unwrap();
        let mut player = PlayerStateTracker::new();
        player.on_create_success(1, 1);
        player.on_new_map("Realm", 1);
        for _ in 0..201 {
            loot.insert_loot_drop(&NewLootDrop {
                timestamp: 61_000,
                player: player.capture_snapshot().unwrap(),
                bag_type: LootBagType::White,
                mob_type: 8200,
                mob_name: String::new(),
                items: Vec::new(),
            })
            .unwrap();
        }
        let ctx = egui::Context::default();
        let mut panel = LootPanel::default();
        panel.set_database_paths(PathBuf::new(), path.clone());
        panel.load_history(&loot);
        settle(
            &mut panel.fight_links,
            &panel.history_drops,
            &reader,
            &path,
            &ctx,
        );
        assert_eq!(panel.fight_links.links.len(), 100);
        let generation = panel.fight_links.generation;

        panel.history_offset = 100;
        panel.history_needs_refresh = true;
        panel.load_history(&loot);
        assert_eq!(panel.fight_links.links.len(), 100);
        assert_eq!(panel.fight_links.generation, generation);
        assert_eq!(
            settle(
                &mut panel.fight_links,
                &panel.history_drops,
                &reader,
                &path,
                &ctx
            ),
            vec![100]
        );
        assert_eq!(panel.fight_links.links.len(), 200);

        panel.history_offset = 0;
        panel.history_needs_refresh = true;
        panel.load_history(&loot);
        assert!(panel.fight_links.links.is_empty());
        assert_ne!(panel.fight_links.generation, generation);
        assert_eq!(panel.fight_links.resolved, 0);
    }

    #[test]
    fn combat_changes_retry_misses_and_remove_deleted_links() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("combat.db");
        let mut writer = CombatDatabase::open_writer(&path).unwrap();
        let reader = CombatDatabase::open_reader_at(&path).unwrap();
        let ctx = egui::Context::default();
        let mut cache = FightLinkCache::default();
        let drops = [drop_record(1)];

        settle(&mut cache, &drops, &reader, &path, &ctx);
        assert!(cache.links.is_empty());
        let id = writer.insert_fight(&fight(false)).unwrap();
        settle(&mut cache, &drops, &reader, &path, &ctx);
        assert!(cache.links.is_empty());

        writer
            .mark_boss_killed_by_loot(1, 8200, 61_000)
            .unwrap()
            .expect("escaped fight completed without adding a fight");
        assert_eq!(reader.fight_count().unwrap(), 1);
        settle(&mut cache, &drops, &reader, &path, &ctx);
        assert_eq!(cache.links.get(&1), Some(&FightSelection::Single(id)));

        writer.delete_fight(id).unwrap();
        settle(&mut cache, &drops, &reader, &path, &ctx);
        assert!(cache.links.is_empty());
        let mut grouped = fight(true);
        grouped.encounter_id = Some("dungeon_run".to_string());
        grouped.encounter_run_id = Some("new-run".to_string());
        writer.insert_fight(&grouped).unwrap();
        settle(&mut cache, &drops, &reader, &path, &ctx);
        assert_eq!(
            cache.links.get(&1),
            Some(&FightSelection::Encounter("new-run".to_string()))
        );
    }

    #[test]
    fn metadata_changes_keep_links_visible_during_revalidation() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("combat.db");
        let mut writer = CombatDatabase::open_writer(&path).unwrap();
        let id = writer.insert_fight(&fight(true)).unwrap();
        let reader = CombatDatabase::open_reader_at(&path).unwrap();
        let ctx = egui::Context::default();
        let mut cache = FightLinkCache::default();
        let drops = [drop_record(1)];
        settle(&mut cache, &drops, &reader, &path, &ctx);
        let generation = cache.generation;
        writer
            .insert_death_broadcast(
                "Unmatched player",
                "Test",
                0,
                chrono::Utc::now().timestamp_millis(),
            )
            .unwrap();
        writer.repair_remote_deaths().unwrap();

        cache.refresh(
            &drops,
            reader.data_version().unwrap_or(0) as u64,
            &path,
            &ctx,
        );
        assert_ne!(cache.generation, generation);
        assert!(cache.pending.is_some());
        assert_eq!(cache.links.get(&1), Some(&FightSelection::Single(id)));
        settle(&mut cache, &drops, &reader, &path, &ctx);
        assert_eq!(cache.links.get(&1), Some(&FightSelection::Single(id)));

        writer.delete_fight(id).unwrap();
        cache.refresh(
            &drops,
            reader.data_version().unwrap_or(0) as u64,
            &path,
            &ctx,
        );
        assert_eq!(cache.links.get(&1), Some(&FightSelection::Single(id)));
        settle(&mut cache, &drops, &reader, &path, &ctx);
        assert!(cache.links.is_empty());
    }

    #[test]
    fn history_reset_discards_in_flight_results_without_overlapping_workers() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("combat.db");
        let mut writer = CombatDatabase::open_writer(&path).unwrap();
        let id = writer.insert_fight(&fight(true)).unwrap();
        let reader = CombatDatabase::open_reader_at(&path).unwrap();
        let ctx = egui::Context::default();
        let mut cache = FightLinkCache::default();
        cache.refresh(
            &[drop_record(1)],
            reader.data_version().unwrap_or(0) as u64,
            &path,
            &ctx,
        );
        let old_generation = cache.pending.as_ref().unwrap().generation;
        cache.reset();
        assert_eq!(
            cache.pending.as_ref().unwrap().generation,
            old_generation,
            "a reset retains the old receiver until that worker finishes"
        );
        let mut replacement = drop_record(2);
        replacement.map_seed = 99;
        settle(&mut cache, &[replacement], &reader, &path, &ctx);
        assert!(cache.links.is_empty());
        assert_eq!(cache.resolved, 1);
        assert!(!cache
            .links
            .values()
            .any(|link| *link == FightSelection::Single(id)));
    }

    #[test]
    fn combat_change_discards_in_flight_results_before_revalidation() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("combat.db");
        let mut writer = CombatDatabase::open_writer(&path).unwrap();
        let id = writer.insert_fight(&fight(true)).unwrap();
        let reader = CombatDatabase::open_reader_at(&path).unwrap();
        let ctx = egui::Context::default();
        let mut cache = FightLinkCache::default();
        let drops = [drop_record(1)];
        cache.refresh(
            &drops,
            reader.data_version().unwrap_or(0) as u64,
            &path,
            &ctx,
        );
        let generation = cache.generation;
        writer.delete_fight(id).unwrap();
        settle(&mut cache, &drops, &reader, &path, &ctx);
        assert_ne!(cache.generation, generation);
        assert!(cache.links.is_empty());
    }

    #[test]
    fn revalidation_keeps_links_and_rejects_old_results_while_a_worker_is_pending() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("combat.db");
        let mut writer = CombatDatabase::open_writer(&path).unwrap();
        let id = writer.insert_fight(&fight(true)).unwrap();
        let reader = CombatDatabase::open_reader_at(&path).unwrap();
        let ctx = egui::Context::default();
        let mut cache = FightLinkCache::default();
        let drops = [drop_record(1)];
        settle(&mut cache, &drops, &reader, &path, &ctx);
        let generation = cache.generation;
        let (tx, result) = mpsc::channel();
        cache.pending = Some(PendingFightLinks {
            generation,
            start: 0,
            result,
            handle: None,
        });
        writer.delete_fight(id).unwrap();
        let mut replacement = fight(true);
        replacement.encounter_id = Some("dungeon_run".to_string());
        replacement.encounter_run_id = Some("replacement-run".to_string());
        writer.insert_fight(&replacement).unwrap();

        cache.refresh(
            &drops,
            reader.data_version().unwrap_or(0) as u64,
            &path,
            &ctx,
        );
        assert_ne!(cache.generation, generation);
        assert_eq!(cache.pending.as_ref().unwrap().generation, generation);
        assert_eq!(cache.links.get(&1), Some(&FightSelection::Single(id)));
        tx.send(Ok(vec![(1, Some(FightSelection::Single(id)))]))
            .unwrap();
        settle(&mut cache, &drops, &reader, &path, &ctx);
        assert_eq!(
            cache.links.get(&1),
            Some(&FightSelection::Encounter("replacement-run".to_string()))
        );
    }

    #[test]
    fn background_failure_keeps_work_pending_and_retries() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("combat.db");
        let mut writer = CombatDatabase::open_writer(&path).unwrap();
        let id = writer.insert_fight(&fight(true)).unwrap();
        let reader = CombatDatabase::open_reader_at(&path).unwrap();
        let missing = temp.path().join("missing.db");
        let ctx = egui::Context::default();
        let mut cache = FightLinkCache::default();
        let drops = [drop_record(1)];
        let deadline = Instant::now() + StdDuration::from_secs(10);
        while cache.retry_at.is_none() {
            cache.refresh(
                &drops,
                reader.data_version().unwrap_or(0) as u64,
                &missing,
                &ctx,
            );
            assert!(Instant::now() < deadline);
            std::thread::sleep(StdDuration::from_millis(1));
        }
        assert_eq!(cache.resolved, 0);
        assert!(cache.links.is_empty());
        cache.refresh(
            &drops,
            reader.data_version().unwrap_or(0) as u64,
            &path,
            &ctx,
        );
        assert!(
            cache.pending.is_none(),
            "failed queries are not retried every frame"
        );
        cache.retry_at = None;
        settle(&mut cache, &drops, &reader, &path, &ctx);
        assert_eq!(cache.links.get(&1), Some(&FightSelection::Single(id)));

        writer.delete_fight(id).unwrap();
        let deadline = Instant::now() + StdDuration::from_secs(10);
        while cache.retry_at.is_none() {
            cache.refresh(
                &drops,
                reader.data_version().unwrap_or(0) as u64,
                &missing,
                &ctx,
            );
            assert_eq!(cache.links.get(&1), Some(&FightSelection::Single(id)));
            assert!(Instant::now() < deadline);
            std::thread::sleep(StdDuration::from_millis(1));
        }
        cache.retry_at = None;
        settle(&mut cache, &drops, &reader, &path, &ctx);
        assert!(cache.links.is_empty());
    }
}

#[cfg(test)]
mod async_path_tests {
    use super::*;
    use realmhound_core::loot::{NewLootDrop, PlayerSnapshot};

    fn insert_drop(db: &mut LootDatabase, ts: i64, dungeon: &str) -> i64 {
        db.insert_loot_drop(&NewLootDrop {
            timestamp: ts,
            player: PlayerSnapshot {
                dungeon: dungeon.to_string(),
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
            bag_type: LootBagType::White,
            mob_type: 1,
            mob_name: "Boss".to_string(),
            items: Vec::new(),
        })
        .unwrap()
    }

    #[test]
    fn late_history_completion_preserves_newer_dirty_flag() {
        let temp = tempfile::tempdir().unwrap();
        let loot_path = temp.path().join("loot.db");
        let combat_path = temp.path().join("combat.db");
        let mut writer = LootDatabase::open_writer(&loot_path, None).unwrap();
        insert_drop(&mut writer, 1_000, "The Shatters");
        let reader = LootDatabase::open_reader_at(&loot_path).unwrap();

        let mut panel = LootPanel::default();
        panel.set_database_paths(loot_path, combat_path);
        let ctx = egui::Context::default();

        panel.schedule_history_load(&reader, &ctx);
        assert!(!panel.history_needs_refresh);
        // Simulate a new drop arriving while the previous history query is in flight.
        panel.mark_history_dirty();
        assert!(panel.history_needs_refresh);

        let deadline = Instant::now() + StdDuration::from_secs(5);
        while panel.history_slot.is_pending() {
            panel.poll_background_tasks(&ctx);
            assert!(Instant::now() < deadline, "history worker timed out");
            std::thread::sleep(StdDuration::from_millis(1));
        }

        assert_eq!(panel.history_drops.len(), 1);
        assert!(
            panel.history_needs_refresh,
            "completing an older history load must not clear a newer dirty flag"
        );
    }

    #[test]
    fn delete_completion_is_observed_without_panel_show() {
        let temp = tempfile::tempdir().unwrap();
        let loot_path = temp.path().join("loot.db");
        let combat_path = temp.path().join("combat.db");
        let mut writer = LootDatabase::open_writer(&loot_path, None).unwrap();
        let drop_id = insert_drop(&mut writer, 1_000, "The Shatters");
        drop(writer);

        let mut panel = LootPanel::default();
        panel.set_database_paths(loot_path.clone(), combat_path.clone());
        panel.selected_for_delete.insert(drop_id);
        panel.autocomplete_cache.loaded = true;
        panel.history_needs_refresh = false;

        let ctx = egui::Context::default();
        let lp = loot_path.clone();
        let cp = combat_path.clone();
        panel.delete_slot.spawn("test-delete", ctx, move || {
            let mut w = LootDatabase::open_writer(&lp, Some(&cp)).map_err(|e| e.to_string())?;
            w.delete_drops(&[drop_id]).map_err(|e| e.to_string())
        });

        let mut observed = false;
        let deadline = Instant::now() + StdDuration::from_secs(5);
        while !observed {
            observed = panel.poll_delete_completion();
            assert!(Instant::now() < deadline, "delete worker timed out");
            std::thread::sleep(StdDuration::from_millis(1));
        }

        assert!(panel.selected_for_delete.is_empty());
        assert!(panel.history_needs_refresh);
        assert!(!panel.autocomplete_cache.loaded);
        let reader = LootDatabase::open_reader_at(&loot_path).unwrap();
        assert_eq!(reader.total_drops().unwrap(), 0);
    }
}

#[cfg(test)]
mod date_filter_tests {
    use super::*;
    use chrono::FixedOffset;

    fn clock(rfc3339: &str) -> DateTime<FixedOffset> {
        DateTime::parse_from_rfc3339(rfc3339).unwrap()
    }

    fn millis(rfc3339: &str) -> i64 {
        clock(rfc3339).timestamp_millis()
    }

    #[test]
    fn today_starts_at_the_users_midnight() {
        // 22:30 in UTC-3 is already the next day in UTC.
        assert_eq!(
            DateFilter::Today.range_millis_at(clock("2026-12-15T22:30:00-03:00")),
            (
                millis("2026-12-15T00:00:00-03:00"),
                millis("2026-12-15T22:30:00-03:00")
            )
        );
        // 01:00 in UTC+2 is still the previous day in UTC.
        assert_eq!(
            DateFilter::Today
                .range_millis_at(clock("2026-12-15T01:00:00+02:00"))
                .0,
            millis("2026-12-15T00:00:00+02:00")
        );
    }

    #[test]
    fn custom_range_covers_whole_local_days_in_either_order() {
        let day = |d| NaiveDate::from_ymd_opt(2026, 12, d).unwrap();
        let expected = (
            millis("2026-12-01T00:00:00-03:00"),
            millis("2026-12-04T00:00:00-03:00") - 1,
        );
        for (start, end) in [(day(1), day(3)), (day(3), day(1))] {
            let filter = DateFilter::Custom { start, end };
            let now = clock("2026-12-15T12:00:00-03:00");
            assert_eq!(filter.range_millis_at(now), expected);
        }
    }

    #[test]
    fn rolling_ranges_end_now() {
        let now = clock("2026-12-15T12:00:00+02:00");
        let end = now.timestamp_millis();
        assert_eq!(
            DateFilter::Last24Hours.range_millis_at(now),
            (millis("2026-12-14T12:00:00+02:00"), end)
        );
        assert_eq!(
            DateFilter::ThisWeek.range_millis_at(now),
            (millis("2026-12-08T12:00:00+02:00"), end)
        );
        assert_eq!(DateFilter::AllTime.range_millis_at(now), (0, end));
    }

    #[test]
    fn dropdown_options_round_trip_and_preserve_custom() {
        assert_eq!(DateFilter::DROPDOWN_OPTIONS[0], ("today", "Today"));
        assert_eq!(DateFilter::DROPDOWN_OPTIONS[1], ("24h", "Last 24h"));

        for &(key, _) in DateFilter::DROPDOWN_OPTIONS {
            let parsed = DateFilter::from_key(key, DateFilter::AllTime);
            assert_eq!(parsed.as_key(), key);
        }

        let existing = DateFilter::Custom {
            start: NaiveDate::from_ymd_opt(2026, 12, 1).unwrap(),
            end: NaiveDate::from_ymd_opt(2026, 12, 5).unwrap(),
        };
        assert_eq!(DateFilter::from_key("custom", existing), existing);
    }
}
