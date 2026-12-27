//! Combat History panel - browsable record of reconstructed boss fights.
//!
//! Lists recent fights as cards (dungeon portal, boss portrait, time, local
//! character, participant count, duration) and opens a DPS
//! breakdown when a card is selected. All figures come from data already
//! persisted by the combat engine; each damage value carries a provenance badge
//! so the UI never presents unavailable data as a factual zero.

use crate::ui_ext::HoverTooltipExt;
use std::collections::{HashMap, HashSet};
use std::time::Instant;

use chrono::{Local, TimeZone};
use eframe::egui::{self, Color32, RichText, ScrollArea};
use realmhound_core::{
    assets::{
        get_asset_manager, get_dungeon_portal_map, is_mv_boss, BossGroup, CatalogEntry,
        DungeonPortalMap, MV_UMI_TYPE,
    },
    combat::{
        build_bundle, sanitize_player_name, AbilityActivation, BoostWindow, CombatDatabase,
        DamageProvenance, DamageTakenProvenance, EncounterRecord, FightCardCursor, FightQuery,
        FightRecord, FightSelection, FightSummary, ParticipantEndStatus, ParticipantRecord,
        WeaponContribution, LOOT_LINK_POST_MS, LOOT_LINK_PRE_MS,
    },
    loot::{LootDatabase, LootDropRecord, LootItemRecord},
};

use crate::panels::loot::DateFilter;
use crate::panels::{empty_state, empty_state_lines, AppAction, Panel, PanelContext};
use crate::rendering::modifier_chips::{
    self, DIMITUS_OBJECT_ID, WHITE_BAG_OBJECT_ID, XP_BOOSTER_OBJECT_ID,
};
use crate::rendering::EmbeddedIcon;

/// How often to poll the fight count for new fights (wall clock).
const POLL_INTERVAL_MS: u128 = 1000;

/// How many fights are fetched per page. The list starts with one page and
/// grows by another whenever the user scrolls near the bottom.
const PAGE_SIZE: i64 = 200;

/// Fixed height of a fight card in the list.
const CARD_HEIGHT: f32 = 52.0;

/// Oryx the Mad God 3 boss object type. Only these fights show the "Guarded"
/// damage column. The Messenger aux representative (45365) is
/// excluded since guard damage is only tracked on the main O3 body.
const O3_BOSS_TYPE: i32 = 45363;

/// Share of the party's total guarded damage dealt by one player.
fn guarded_damage_share(guarded: Option<i64>, total: Option<i64>) -> Option<f64> {
    let (guarded, total) = (guarded?, total?);
    (total > 0).then(|| guarded as f64 / total as f64 * 100.0)
}

/// Boss HP bar fill for a remaining-HP fraction: green, then orange below half,
/// then red below a quarter. `None` once empty, leaving the grey track bare.
pub(crate) fn boss_hp_fill_color(frac: f32) -> Option<Color32> {
    if frac <= 0.0 {
        None
    } else if frac >= 0.5 {
        Some(Color32::from_rgb(0x7b, 0xbf, 0x34))
    } else if frac >= 0.25 {
        Some(Color32::from_rgb(0xde, 0x73, 0x00))
    } else {
        Some(Color32::from_rgb(0xc0, 0x38, 0x34))
    }
}

/// The overlaid text on a boss HP bar. An uncapped boss (Moonlight Village
/// mechanics boss) has no finite pool, so it reads `<party damage> / ∞`;
/// ordinary bosses read `<start HP> / <max HP>`, or nothing when no HP was ever
/// registered.
fn boss_bar_label(
    boss_object_type: i32,
    start_hp: i64,
    max_hp: i64,
    damage: i64,
) -> Option<String> {
    if is_mv_boss(boss_object_type) {
        Some(format!("{} / ∞", fmt_thousands(damage)))
    } else if max_hp > 0 {
        Some(format!(
            "{} / {}",
            fmt_thousands(start_hp),
            fmt_thousands(max_hp)
        ))
    } else {
        None
    }
}

/// The stat segment of a boss row header in a grouped encounter. An uncapped
/// boss has no finite HP, so its row shows the party's total damage instead of
/// an HP fraction, plus the Moonlight Village spirits it released when any were
/// collected.
fn boss_row_hp_label(
    boss_object_type: i32,
    boss_start_hp: i32,
    boss_max_hp: i32,
    damage: i64,
    spirits: i32,
) -> String {
    if is_mv_boss(boss_object_type) {
        if spirits > 0 {
            format!("Damage {}  ·  Spirits {}", fmt_thousands(damage), spirits)
        } else {
            format!("Damage {}", fmt_thousands(damage))
        }
    } else {
        format!("HP {}/{}", boss_start_hp, boss_max_hp)
    }
}

/// The run-level modes a dungeon card is tagged with, in the order the title
/// lists them. A mode is only ever set for the dungeon that has it (Leisure and
/// Petless for Moonlight Village, hard mode for The Shatters and Spectral
/// Penitentiary), so the tags never mix in practice.
#[derive(Default, Clone, Copy)]
struct RunModes {
    /// Moonlight Village's Leisurely Mode: a Tofu Delicacy was consumed.
    leisurely: bool,
    /// Moonlight Village's Challenge Mode: the local player whacked the
    /// Challenge Gate and lost their pet to a permanent stasis.
    petless: bool,
    /// The dungeon's hard mode: The Shatters' Stone Idol route, or Spectral
    /// Penitentiary's objective-cleared mini-boss taunts.
    hard_mode: bool,
}

/// The dungeon name shown as a card/header title, with the modes the run was
/// played in as tags. Moonlight Village marks a Leisurely run (a Tofu Delicacy
/// was consumed: shorter phases, reduced loot) and a Petless one (the local
/// player whacked the Challenge Gate, which pet-stasises them for the run) --
/// neither is comparable with a normal clear. The Shatters and Spectral
/// Penitentiary mark hard mode the same way, since its extra mechanics (and, in
/// the Shatters, its renamed bosses) make it a different fight.
/// Item display name from the asset catalog, falling back to its id so a missing
/// name never renders an empty cell.
fn item_name(item_id: i32) -> String {
    get_asset_manager()
        .object_name(item_id)
        .filter(|n| !n.is_empty())
        .unwrap_or_else(|| format!("Item 0x{item_id:X}"))
}

/// The sprite shown in the effect column of the condensed Boosts table.
enum BoostIcon {
    /// A game object: the consumable that caused the change, or the affected
    /// stat's potion when the source names no item.
    Item(i32),
    /// A condition with no object of its own (the embedded Damaging / Weak art).
    Condition(EmbeddedIcon),
    /// Nothing to draw (e.g. Invisible, which has no damage effect).
    None,
}

/// One condensed boost row: every occurrence of the same effect from the same
/// source, collapsed into a single line.
///
/// The recorded log is one row per transition, which is exact but unreadable over
/// a long fight -- a repeating gear proc writes a row a second, and each of its
/// occurrences has its own apply/expire pair.
struct CondensedBoost {
    icon: BoostIcon,
    /// e.g. `ATT ↑` for a stat, `Damaging` for a condition.
    effect: String,
    /// The canonical stat this row is about (`ATT`, `SPD`, ...); `None` for
    /// conditions. Used for the one-row-per-stat-and-source rule.
    stat_key: Option<&'static str>,
    /// True when the row came from the `* boost` companion stat, which mirrors the
    /// base stat it is folded into and must not double up with it.
    mirror: bool,
    /// Every amount the effect granted, so a proc that varied shows a range.
    deltas: Vec<i32>,
    duration_ms: i64,
    source: String,
}

impl CondensedBoost {
    /// The amount column: the flat stat move, or the damage multiplier for a
    /// damage condition. A proc that granted different amounts over the fight is
    /// shown as the range it spanned instead of one row per occurrence.
    fn amount(&self) -> String {
        if self.stat_key.is_none() {
            return match self.effect.as_str() {
                "Damaging" => "×1.25".to_string(),
                "Weak" => "×0.5".to_string(),
                _ => "—".to_string(),
            };
        }
        let min = *self.deltas.iter().min().unwrap_or(&0);
        let max = *self.deltas.iter().max().unwrap_or(&0);
        if min == max {
            format!("{min:+}")
        } else {
            format!("{min:+}…{max:+}")
        }
    }
}

/// The effect column for a recorded boost label, plus the stat it belongs to, the
/// mirror flag and the condition art to use.
///
/// The `* boost` labels are the wire's companion stats (`ATT boost` is stat 48);
/// the server folds them into the base stat, so they are labelled apart from it
/// (their held time must never be summed with it) while still claiming the base
/// stat's key for de-duplication.
fn boost_effect(stat: &str) -> (String, Option<&'static str>, bool, Option<EmbeddedIcon>) {
    let (text, key, mirror, icon): (&str, Option<&'static str>, bool, Option<EmbeddedIcon>) =
        match stat {
            "Attack" => ("ATT ↑", Some("ATT"), false, None),
            "ATT boost" => ("ATT boost ↑", Some("ATT"), true, None),
            "Defense" => ("DEF ↑", Some("DEF"), false, None),
            "Speed" => ("SPD ↑", Some("SPD"), false, None),
            "Dexterity" => ("DEX ↑", Some("DEX"), false, None),
            "Vitality" => ("VIT ↑", Some("VIT"), false, None),
            "Wisdom" => ("WIS ↑", Some("WIS"), false, None),
            "Max HP" => ("HP ↑", Some("HP"), false, None),
            "Max MP" => ("MP ↑", Some("MP"), false, None),
            // Damage conditions: the multiplier is the amount, and the game's own
            // status art is the icon.
            "Damaging" => ("Damaging", None, false, Some(EmbeddedIcon::Damaging)),
            "Weak" => ("Weak", None, false, Some(EmbeddedIcon::Weak)),
            other => (other, None, false, None),
        };
    (text.to_string(), key, mirror, icon)
}

/// The label for a rise nothing local can explain: Weak is applied by monsters,
/// everything else is credited to an ally's buff or aura.
fn unexplained_label(stat: &str) -> &'static str {
    if stat == "Weak" {
        "Enemy debuff"
    } else {
        "Ally buff"
    }
}

/// The game-data lookups the source decoding needs. Behind a trait so the rule can
/// be tested without the asset files, which the unit tests do not have.
trait SourceOracle {
    fn id_for_name(&self, name: &str) -> Option<i32>;
    fn declares(&self, item: i32, stat: &str) -> bool;
}

struct AssetOracle;

impl SourceOracle for AssetOracle {
    fn id_for_name(&self, name: &str) -> Option<i32> {
        get_asset_manager().object_id_for_display_name(name)
    }

    /// Whether an item's own XML declares the effect a boost label names: a stat
    /// buff for a stat label, a condition for a condition label. An item with no
    /// ability data at all counts as declaring it: unverifiable is not disproven,
    /// and a gear proc comes from an enchantment the item itself never lists.
    fn declares(&self, item: i32, stat: &str) -> bool {
        let am = get_asset_manager();
        if am.ability_effects(item).is_none() {
            return true;
        }
        match realmhound_core::combat::stat_kind_for_boost_label(stat) {
            Some(kind) => am.item_declares_stat_boost(item, kind),
            None => am.item_declares_condition(item, stat),
        }
    }
}

/// Split a recorded boost source into a display label and the item it names.
///
/// The wire carries no source id, so the tracker infers one and the UI presents it
/// as an inference. Current rows name the item (or `Ally buff` / `Enemy debuff`)
/// and carry the resolved item id on the window itself, so the icon is exactly the
/// item involved -- a name round-trip could draw the shiny variant of an item the
/// player does not own. Rows written before that field existed are decoded from
/// their wording instead, and re-checked against the item's own declaration: they
/// named whatever the player had just used, which is how a spell came to own an
/// Attack boost on a card recorded by an older build.
fn boost_source(source: &str, item: Option<i32>, stat: &str) -> (String, Option<i32>) {
    boost_source_with(&AssetOracle, source, item, stat)
}

fn boost_source_with(
    oracle: &dyn SourceOracle,
    source: &str,
    item: Option<i32>,
    stat: &str,
) -> (String, Option<i32>) {
    if let Some(rest) = source.strip_prefix("consumable (") {
        if let Some(name) = rest.strip_suffix(") [inferred]") {
            // A row that carries an id was checked against the game data as it was
            // written; only the name-only rows older builds wrote are re-checked.
            if let Some(id) = item {
                return (name.to_string(), Some(id));
            }
            let id = oracle.id_for_name(name);
            if let Some(id) = id {
                if !oracle.declares(id, stat) {
                    // The item cannot cause this change, so the row was miscredited.
                    return (unexplained_label(stat).to_string(), None);
                }
            }
            return (name.to_string(), id);
        }
    }
    if let Some(rest) = source.strip_prefix("local item use (0x") {
        if let Some(hex) = rest.strip_suffix(") [inferred]") {
            // Same wording rule as above: a recorded id was checked when the row was
            // written, and the hex an older build inlined is re-checked here.
            let id = item.or_else(|| i32::from_str_radix(hex, 16).ok());
            if item.is_none() {
                if let Some(id) = id {
                    if !oracle.declares(id, stat) {
                        // The item cannot cause this change, so the row was miscredited.
                        return (unexplained_label(stat).to_string(), None);
                    }
                }
            }
            return (format!("Item use 0x{hex}"), id);
        }
    }
    if source.starts_with("external (") {
        // Rows recorded before the sources were named for what they are all read as
        // one generic "external" note; Weak is a monster-applied debuff, so it is
        // relabelled here instead of being shown as an ally's buff.
        return (unexplained_label(stat).to_string(), None);
    }
    (source.to_string(), item)
}

/// Condense a fight's recorded boost log into one row per effect and source.
///
/// Only rising transitions open a session: a fall either closes the window it ends
/// (and is already that window's `end`) or is an expiry nothing can be attributed
/// to, so listing falls separately would double every buff.
fn condensed_boosts(boosts: &[BoostWindow]) -> Vec<CondensedBoost> {
    let mut rows: Vec<CondensedBoost> = Vec::new();
    for b in boosts.iter().filter(|b| b.to > b.from) {
        let (effect, stat_key, mirror, condition_icon) = boost_effect(&b.stat);
        // A condition that turns on and off between two updates carries no duration:
        // it is a mask artifact, not a buff anyone held, so it is dropped instead of
        // listed as a 0:00 row. Conditions are the labels with no stat behind them.
        if stat_key.is_none() && b.end_offset_ms <= b.start_offset_ms {
            continue;
        }
        let (source, item) = boost_source(&b.source, b.source_item, &b.stat);
        // A `* boost` stat mirrors the base stat's move, so it only stands alone
        // when no base-stat row was recorded for the same source.
        if mirror
            && rows
                .iter()
                .any(|r| r.stat_key == stat_key && !r.mirror && r.source == source)
        {
            continue;
        }
        // Icon precedence: the condition's own art, then the consumable, then the
        // affected stat's potion.
        let icon = if let Some(icon) = condition_icon {
            BoostIcon::Condition(icon)
        } else if let Some(id) = item {
            BoostIcon::Item(id)
        } else if let Some(id) = stat_key.and_then(crate::panels::character_card::stat_potion_id) {
            BoostIcon::Item(id)
        } else {
            BoostIcon::None
        };
        let held = (b.end_offset_ms - b.start_offset_ms).max(0);
        let delta = b.to - b.from;
        if let Some(row) = rows
            .iter_mut()
            .find(|r| r.effect == effect && r.source == source)
        {
            row.duration_ms += held;
            row.deltas.push(delta);
        } else {
            rows.push(CondensedBoost {
                icon,
                effect,
                stat_key,
                mirror,
                deltas: vec![delta],
                duration_ms: held,
                source,
            });
        }
    }
    rows
}

/// A section header in the fight card: the same bold, light blue 15px the
/// character page's stat cards title their sections with, so the two read as one
/// design. Returns the response so the caller can attach a tooltip.
fn section_header(ui: &mut egui::Ui, text: &str) -> egui::Response {
    ui.label(
        RichText::new(text)
            .strong()
            .size(crate::panels::derived_stats::HEADER_SIZE)
            .color(crate::panels::derived_stats::HEADER_COLOR),
    )
}

/// The distinct items that can spawn a summoned creature, and the hover that lists
/// them with how they spawn it.
///
/// Sources are deduplicated by name so an item and its `(SB)`/shiny variants read
/// as one item (they spawn the same creature), which is what makes "from Sovereign
/// Mace" possible instead of "from 2 items". Returns `(names, tooltip)`; both empty
/// when no item declares the creature (a pet, or an entity the game spawns itself).
fn summon_source_labels(
    sources: &[realmhound_core::assets::SummonSource],
) -> (Vec<String>, String) {
    let mut names: Vec<String> = Vec::new();
    let mut lines: Vec<String> = Vec::new();
    for s in sources {
        if !names.iter().any(|n| n == &s.item_name) {
            names.push(s.item_name.clone());
        }
        let line = match s.chance {
            c if c > 0.0 && c < 1.0 => format!(
                "{} ({}, {:.0}% chance)",
                s.item_name,
                s.trigger.label(),
                c * 100.0
            ),
            _ => format!("{} ({})", s.item_name, s.trigger.label()),
        };
        if !lines.iter().any(|l| l == &line) {
            lines.push(line);
        }
    }
    let tooltip = if lines.is_empty() {
        String::new()
    } else if lines.len() == 1 {
        format!("Summoned by {}", lines[0])
    } else {
        format!("Summoned by:\n  {}", lines.join("\n  "))
    };
    (names, tooltip)
}

/// One row per pet or summon *entity type and source pair*, summing the instances.
///
/// A Summoner mace spawns a fresh Bear on every use, so a long fight lists dozens
/// of one-creature rows that say nothing extra: the split that matters is between
/// entity types, not between instances of the same one. Rows are keyed by what
/// names the creature -- its own object type for a summon, its skin for a pet --
/// *and* by the item that created it with its enchants, so one summon is never
/// merged under two items (a `Summon Bear` row cannot end up claiming both a
/// Sovereign Mace and its `(SB)` twin), while the same item used with different
/// enchants shows as two rows. Rows recorded before a type or source was stored
/// (all zero there) collapse into the single generic row they were already
/// labelled with. Returns the rows by damage, highest first, matching the
/// per-instance order they replace.
fn group_summons(
    summons: &[realmhound_core::combat::SummonContribution],
) -> Vec<realmhound_core::combat::SummonContribution> {
    /// What names a row: pets by skin, summons by creature type, each with the
    /// item that created it.
    fn key_of(s: &realmhound_core::combat::SummonContribution) -> (bool, i32, i32, Vec<u16>) {
        if s.is_pet {
            (true, s.pet_type, 0, Vec::new())
        } else {
            (
                false,
                s.object_type,
                s.source_item,
                s.source_enchants.clone(),
            )
        }
    }
    let mut out: Vec<realmhound_core::combat::SummonContribution> = Vec::new();
    for s in summons {
        let key = key_of(s);
        match out.iter_mut().find(|g| key_of(g) == key) {
            Some(g) => {
                g.damage += s.damage;
                g.hits += s.hits;
            }
            None => out.push(s.clone()),
        }
    }
    out.sort_by(|a, b| b.damage.cmp(&a.damage).then(b.hits.cmp(&a.hits)));
    out
}

/// The horizontal padding a card leaves inside its own outline, on every side.
const CARD_PADDING: f32 = 6.0;

/// The Blood Ritual tier a fight was fought under, from the id its own record
/// carries (see `CombatTracker::local_state_windows`). A fight recorded before the
/// tier was stored has the plain source and resolves to `None`.
fn fight_ritual_id(boosts: &[BoostWindow]) -> Option<&str> {
    boosts
        .iter()
        .find(|b| b.stat == "Blood Ritual" && b.to > b.from)?
        .source
        .strip_prefix("character state:")
}

/// A section divider: the empty row it occupies is allocated at `width` so the
/// card keeps the width the stats table gives it, and where the rule goes is
/// recorded for [`paint_divider_rows`] to draw once the card's own width is known.
///
/// The rules cannot be laid here. The card grows to its widest section -- the stats
/// table, whose grid lays out a few tens of points wider than the width this module
/// computes for it -- so a rule of that computed width would stop short of the
/// card's right edge while its left margin stayed at the card's padding, which is
/// exactly the lopsided look this replaced.
fn section_divider(ui: &mut egui::Ui, width: f32) {
    let width = width.min(ui.available_width()).max(1.0);
    let (rect, _) = ui.allocate_exact_size(egui::vec2(width, 7.0), egui::Sense::hover());
    let y = rect.center().y;
    ui.data_mut(|d| {
        let mut rows = d
            .get_persisted::<Vec<f32>>(divider_rows_id())
            .unwrap_or_default();
        rows.push(y);
        d.insert_persisted(divider_rows_id(), rows);
    });
}

/// Where the rules of the card currently being laid out belong (see
/// [`section_divider`]). One card is drawn at a time, so a single slot serves.
fn divider_rows_id() -> egui::Id {
    egui::Id::new("my_performance_divider_rows")
}

/// Start a card: forget any rule positions from the previous one.
fn clear_divider_rows(ui: &mut egui::Ui) {
    ui.data_mut(|d| d.insert_persisted(divider_rows_id(), Vec::<f32>::new()));
}

/// Draw the card's section rules across its own content box, so the gap on the
/// right of a rule matches the card's padding on the left, whatever width the
/// card ended up with.
fn paint_divider_rows(ui: &egui::Ui, content: egui::Rect) {
    let rows = ui.data_mut(|d| {
        let rows = d
            .get_persisted::<Vec<f32>>(divider_rows_id())
            .unwrap_or_default();
        d.insert_persisted(divider_rows_id(), Vec::<f32>::new());
        rows
    });
    if rows.is_empty() {
        return;
    }
    let stroke = ui.visuals().widgets.noninteractive.bg_stroke;
    for y in rows {
        ui.painter()
            .hline(content.left()..=content.right(), y, stroke);
    }
}

/// Where a section divider ends on a card that draws its own sections: the right
/// edge of the Stats table's Blood Ritual column, which is what sets the card's
/// own width. Using the panel's available width here instead would make the
/// divider claim the whole panel and stretch the card with it.
fn section_divider_width(ui: &egui::Ui) -> f32 {
    let w = crate::panels::derived_stats::attr_col_widths(ui);
    // The grid lays out twelve columns (the stat icon, then two five-column
    // groups) with `STATS_GRID_GAP` between each pair.
    STATS_ICON_CELL
        + 2.0 * (w.total + w.gear + w.exalt + w.crucible + w.blood_ritual)
        + STATS_GRID_GAP * 11.0
}

/// The rounded box around one boss's expanded section in a grouped run: the same
/// thin outline and 8px corners the character page's stat cards use.
fn section_frame(ui: &egui::Ui) -> egui::Frame {
    egui::Frame::NONE
        .stroke(egui::Stroke::new(
            1.0_f32,
            crate::ui_colors::card_stroke(ui.visuals()),
        ))
        .corner_radius(8.0)
        .inner_margin(CARD_PADDING)
}

/// Horizontal gap between the Stats table's columns.
const STATS_GRID_GAP: f32 = 16.0;
/// Width of the Stats table's leading stat-icon cell.
const STATS_ICON_CELL: f32 = 16.0;

/// A PgUp / PgDn page delta in points for the visible height, or `None` when
/// neither key was pressed this frame. The fight card pages through its own scroll
/// area with these, since egui's scroll area does not handle them itself.
fn page_scroll_delta(ui: &egui::Ui) -> Option<f32> {
    let page = (ui.available_height() * 0.9).max(80.0);
    let (up, down) = ui.input(|i| {
        (
            i.key_pressed(egui::Key::PageUp),
            i.key_pressed(egui::Key::PageDown),
        )
    });
    match (up, down) {
        (true, false) => Some(-page),
        (false, true) => Some(page),
        _ => None,
    }
}

/// Merge a run's per-phase boost timelines into one, shifting each phase's offsets
/// by its start relative to the run's, so the merged list reads against the run.
fn merge_run_boosts(enc: &EncounterRecord) -> Vec<BoostWindow> {
    let mut out: Vec<BoostWindow> = Vec::new();
    for phase in &enc.phases {
        let shift = (phase.started_at - enc.started_at).max(0);
        for b in &phase.boosts {
            out.push(BoostWindow {
                start_offset_ms: b.start_offset_ms + shift,
                end_offset_ms: b.end_offset_ms + shift,
                stat: b.stat.clone(),
                from: b.from,
                to: b.to,
                source: b.source.clone(),
                source_item: b.source_item,
            });
        }
    }
    out.sort_by_key(|b| (b.start_offset_ms, b.end_offset_ms));
    out
}

/// Merge a run's per-phase ability activations, shifted like the boost windows.
fn merge_run_abilities(enc: &EncounterRecord) -> Vec<AbilityActivation> {
    let mut out: Vec<AbilityActivation> = Vec::new();
    for phase in &enc.phases {
        let shift = (phase.started_at - enc.started_at).max(0);
        for a in &phase.abilities {
            out.push(AbilityActivation {
                item_id: a.item_id,
                enchants: a.enchants.clone(),
                start_offset_ms: a.start_offset_ms + shift,
                window_ms: a.window_ms,
                damage: a.damage,
                hits: a.hits,
                form_skin: a.form_skin,
            });
        }
    }
    out.sort_by_key(|a| a.start_offset_ms);
    out
}

/// Draw the dungeon-modifier rows shown directly under a fight card's
/// `Dungeon · Date time` line: the modifier chips first, then the total
/// Loot/Dust/XP bonuses they grant. Both rows are omitted when the instance
/// recorded no mods (realms, hubs, unmodified dungeons, pre-tracking cards).
fn draw_dungeon_mod_rows(
    ui: &mut egui::Ui,
    sprite_renderer: &mut crate::rendering::SpriteRenderer,
    tokens: &[String],
) {
    if tokens.is_empty() {
        return;
    }
    let chips = modifier_chips::chips_from_tokens(tokens);
    let text_color = Color32::GRAY;
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = 6.0;
        for (idx, chip) in chips.iter().enumerate() {
            if idx > 0 {
                ui.label(RichText::new(",").color(text_color));
            }
            let chip_response = ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 3.0;
                let icon_size = egui::vec2(20.0, 20.0);
                if chip.is_dimitus {
                    let (rect, _) = ui.allocate_exact_size(icon_size, egui::Sense::hover());
                    sprite_renderer.draw_outlined_sprite_in_rect(ui, DIMITUS_OBJECT_ID, rect);
                } else if let Some(icon) = chip.modifier_icon {
                    let (rect, _) = ui.allocate_exact_size(icon_size, egui::Sense::hover());
                    sprite_renderer.draw_modifier_icon(ui, icon, rect);
                } else if let Some(icon) = modifier_chips::mod_type_icon(chip.mod_type) {
                    let (rect, _) = ui.allocate_exact_size(icon_size, egui::Sense::hover());
                    sprite_renderer.draw_embedded_icon(ui, icon, rect);
                } else if let Some(glyph) = modifier_chips::mod_type_glyph(chip.mod_type) {
                    ui.label(RichText::new(glyph).color(text_color));
                }
                ui.label(RichText::new(&chip.name).color(text_color));
            });
            if chip_response.response.hovered() {
                if let Some(tooltip) = modifier_tooltip(&chip.token) {
                    chip_response.response.hover_tip(tooltip);
                }
            }
        }
    });

    let bonus = realmhound_core::dungeon_modifiers::total_bonus(tokens);
    if bonus.loot <= 0 && bonus.dust <= 0 && bonus.xp <= 0 {
        return;
    }
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = 12.0;
        if bonus.loot > 0 {
            draw_reward_icon(ui, sprite_renderer, None, WHITE_BAG_OBJECT_ID);
            ui.label(RichText::new(format!("Loot +{}%", bonus.loot)).color(text_color));
        }
        if bonus.dust > 0 {
            draw_reward_icon(ui, sprite_renderer, Some(EmbeddedIcon::DustGrey), -1);
            ui.label(RichText::new(format!("Dust +{}%", bonus.dust)).color(text_color));
        }
        if bonus.xp > 0 {
            draw_reward_icon(ui, sprite_renderer, None, XP_BOOSTER_OBJECT_ID);
            ui.label(RichText::new(format!("XP +{}%", bonus.xp)).color(text_color));
        }
    });
}

/// Draw one reward icon (white bag, grey dust, or XP booster) at chip size.
fn draw_reward_icon(
    ui: &mut egui::Ui,
    sprite_renderer: &mut crate::rendering::SpriteRenderer,
    embedded: Option<EmbeddedIcon>,
    object_id: i32,
) {
    let (rect, _) = ui.allocate_exact_size(egui::vec2(20.0, 20.0), egui::Sense::hover());
    match embedded {
        Some(icon) => {
            sprite_renderer.draw_embedded_icon(ui, icon, rect);
        }
        None => {
            sprite_renderer.draw_outlined_sprite_in_rect(ui, object_id, rect);
        }
    }
}

/// Hover text for a modifier: its in-game description plus reward bonuses,
/// resolved from the locally extracted `mods.xml`. `None` when nothing is known.
fn modifier_tooltip(token: &str) -> Option<String> {
    let def = get_asset_manager().modifier_def(token)?;
    let mut lines = Vec::new();
    let description = def.description.trim();
    if !description.is_empty() {
        lines.push(description.to_string());
    }
    let bonuses: Vec<String> = [(def.loot, "Loot"), (def.dust, "Dust"), (def.xp, "XP")]
        .into_iter()
        .filter(|(value, _)| *value > 0)
        .map(|(value, label)| format!("{label} +{value}%"))
        .collect();
    if !bonuses.is_empty() {
        lines.push(bonuses.join(" · "));
    }
    (!lines.is_empty()).then(|| lines.join("\n"))
}

fn dungeon_display_name(portal_map: &DungeonPortalMap, dungeon: &str, modes: RunModes) -> String {
    let name = portal_map.normalize_dungeon_name(dungeon);
    let mut tags: Vec<&str> = Vec::new();
    if modes.leisurely {
        tags.push("Leisure");
    }
    if modes.petless {
        tags.push("Petless");
    }
    if modes.hard_mode {
        tags.push("HM");
    }
    if tags.is_empty() {
        name
    } else {
        format!("{name} ({})", tags.join(", "))
    }
}

/// Draw a boss portrait. Hard mode reveals the Forgotten King as King Azamoth
/// without swapping in another object, so his card is drawn from the extra frame
/// of his own sprite sheet ([`shatters_hm_boss_sprite`]); every other boss uses
/// the sprite of its object type.
fn draw_boss_sprite(
    sprite_renderer: &mut crate::rendering::SpriteRenderer,
    ui: &egui::Ui,
    object_type: i32,
    shatters_hm: bool,
    rect: egui::Rect,
) {
    if shatters_hm {
        if let Some((sheet, frame)) = realmhound_core::assets::shatters_hm_boss_sprite(object_type)
        {
            if sprite_renderer.draw_outlined_sprite_by_sheet(ui, sheet, frame, rect) {
                return;
            }
        }
    }
    // A boss whose art is larger than the portrait cell is fitted to it instead
    // of being drawn at 1x (its smallest integer scale) and spilling over the
    // row: The Shattered Queen's 32x32 statue in a 22px phase row.
    sprite_renderer.draw_outlined_sprite_fitting_cell(ui, object_type, rect);
}

/// Draw a Moonlight Village spirit tally sprite: the dancers share the bundled
/// spirit flame, while Kitsune Umi's own spirits (her phases and her total) use
/// the "Concentrated Soul Fire" object sprite. Falls back to the shared flame
/// when the object sprite isn't available, so a tally is never left blank.
fn draw_spirit_sprite(
    sprite_renderer: &mut crate::rendering::SpriteRenderer,
    ui: &egui::Ui,
    umi: bool,
    rect: egui::Rect,
) {
    if umi
        && sprite_renderer.draw_sprite_in_rect(
            ui,
            realmhound_core::assets::MV_UMI_SPIRIT_TYPE,
            rect,
        )
    {
        return;
    }
    // `draw_embedded_icon_fitted` keeps the flame's own aspect ratio instead of
    // stretching it to the rect (it is a tall 24x48 sprite in a square cell).
    sprite_renderer.draw_embedded_icon_fitted(ui, EmbeddedIcon::MvSpirit, rect);
}

/// A boss row's stats split around its spirit tally, so the spirit sprite can be
/// drawn directly before the count: `(leading, spirits)`, where `spirits` is
/// `Some` only for a Moonlight Village phase that collected any.
fn boss_row_stats_parts(
    boss_object_type: i32,
    boss_start_hp: i32,
    boss_max_hp: i32,
    damage: i64,
    spirits: i32,
) -> (String, Option<i32>) {
    if is_mv_boss(boss_object_type) && spirits > 0 {
        (
            format!("Damage {}  ·  ", fmt_thousands(damage)),
            Some(spirits),
        )
    } else {
        (
            boss_row_hp_label(
                boss_object_type,
                boss_start_hp,
                boss_max_hp,
                damage,
                spirits,
            ),
            None,
        )
    }
}

/// The header line for a Moonlight Village spirit total, carrying the loot tier
/// the total earned ("(Tier:N)", 4 being the best). `umi` scores the total on
/// Kitsune Umi's own thresholds; a Leisurely Mode dance is scored on them too.
fn spirit_total_label(label: &str, spirits: i32, leisurely: bool, umi: bool) -> String {
    match realmhound_core::assets::mv_spirit_tier(spirits, leisurely, umi) {
        Some(tier) => format!("{label}{spirits} (Tier:{tier})"),
        None => format!("{label}{spirits}"),
    }
}

/// Cached autocomplete data (distinct bosses/dungeons) for search suggestions.
#[derive(Default)]
struct AutocompleteCache {
    dungeons: Vec<String>,
    bosses: Vec<(i32, String)>,
    players: Vec<(String, i32, u32, u32)>,
    /// Distinct participant counts present in the DB, ascending.
    participant_counts: Vec<i64>,
    loaded: bool,
}

/// A single suggestion row in the search autocomplete popup.
#[derive(Clone)]
enum SearchResult {
    Dungeon {
        name: String,
        icon_id: i32,
        display_name: String,
    },
    Boss {
        object_type: i32,
        name: String,
    },
    Player {
        name: String,
        icon_id: i32,
        tex1: u32,
        tex2: u32,
    },
    PlayerCount {
        count: i64,
    },
}

/// A pending destructive action awaiting confirmation in the modal dialog.
///
/// Delete actions snapshot the exact set of rows at the moment the dialog opens
/// so that later filter changes cannot alter what gets removed on confirm.
#[derive(Clone)]
enum ConfirmAction {
    /// Delete the entries that were checked when opened.
    DeleteSelected(Vec<FightSelection>),
}

/// Combat History panel state.
pub struct CombatHistoryPanel {
    /// Loaded fight summaries for the list (most recent first).
    summaries: Vec<FightSummary>,
    /// Loot drops correlated to each fight/encounter selection.
    loot_links: HashMap<FightSelection, Vec<LootDropRecord>>,
    /// Currently opened selection (single fight or grouped encounter), if any.
    selected: Option<FightSelection>,
    /// Cached full record for an opened standalone fight.
    detail: Option<std::sync::Arc<FightRecord>>,
    /// Cached full record for an opened multi-phase encounter.
    encounter: Option<std::sync::Arc<EncounterRecord>>,
    /// Which phase rows are expanded in the encounter Phases section.
    expanded_phases: std::collections::HashSet<i64>,
    /// Free-text search box contents.
    search: String,
    /// Active dungeon filter (exact name).
    filter_dungeon: Option<String>,
    /// Active boss filter (object type + display name for the chip).
    filter_boss: Option<(i32, String)>,
    /// Active character filter (char id + display name for the chip).
    filter_char: Option<(i32, String)>,
    /// Active player-IGN filter (IGN + most-recent character sprite/dyes for the chip).
    filter_player: Option<(String, i32, u32, u32)>,
    /// Active participant-count filter (exact roster size).
    filter_player_count: Option<i64>,
    /// Active date-range filter for the fight list.
    filter_date: DateFilter,
    /// Whether the date-range dropdown is currently open (its popup paints over
    /// the cards without blocking them, so we suppress card clicks while open).
    date_menu_open: bool,
    /// When the fight count was last polled.
    last_poll: Option<Instant>,
    /// Force a reload on the next frame (filters changed / tab entered).
    needs_refresh: bool,
    /// Current page-growing limit passed to `list_fights`. Starts at one
    /// [`PAGE_SIZE`] and grows by a page when the user scrolls near the bottom.
    /// Reset to one page whenever the query changes.
    loaded_limit: i64,
    /// Whether the last reload filled the whole window, i.e. more rows may exist
    /// past the ones currently loaded. Drives scroll-triggered load-more.
    has_more: bool,
    /// Filter state used for the last successful reload, so a filter/search/date
    /// change resets the paging window while a poll/grow reload preserves it.
    last_query: Option<CombatFilterKey>,
    /// Whether the last reload attempt failed (throttles retries).
    last_refresh_failed: bool,
    /// Show the Raw DMG column in the detail table.
    show_dmg: bool,
    /// Show the Hits column in the detail table.
    show_hits: bool,
    /// Show the Damage taken column in the detail table.
    show_damage_taken: bool,
    /// Show the Damage blocked column in the detail table.
    show_damage_blocked: bool,
    /// Show the guarded-damage share column for O3 cards. Off by default.
    show_guarded_pct: bool,
    /// Whether the Team Overview table shows the "Hits taken" column. Off by
    /// default: it is a per-player survivability detail, not a headline figure.
    show_hits_taken: bool,
    /// Whether the fight card shows the "My Performance" tab instead of the
    /// roster overview. Both sit above the card's header, under its own divider.
    show_performance: bool,
    /// The fight card's scroll offset, tracked so PgUp / PgDn can page the card.
    detail_scroll_offset: f32,
    /// A pending PgUp / PgDn scroll applied to the next frame's fight card.
    detail_scroll_delta: Option<f32>,
    /// Cached distinct bosses/dungeons for search autocomplete.
    autocomplete: AutocompleteCache,
    /// Whether the search suggestion popup is open.
    search_popup_open: bool,
    /// Keyboard-selected suggestion index (None = no selection).
    search_selected_index: Option<usize>,
    /// Previous search text, to reset the selection when it changes.
    search_prev_text: String,
    /// Active group filter keys (`BossGroup::as_str`); empty means "all groups".
    filter_groups: std::collections::HashSet<&'static str>,
    /// Secret-stat toggle filters (union): only cards with the enabled flag show.
    filter_lone_fighter: bool,
    filter_last_hero: bool,
    filter_most_damage_taken: bool,
    filter_close_calls: bool,
    /// Boss-group tooltip entries, built once on first hover for each group.
    tooltip_catalogs: HashMap<BossGroup, Vec<CatalogEntry>>,
    /// Entries checked for batch deletion.
    selected_for_delete: std::collections::HashSet<FightSelection>,
    /// All fight selections matching the current filters, refreshed on reload.
    /// Backs the "Select filtered" toggle without querying every frame.
    filtered_selection: Vec<FightSelection>,
    /// Pending destructive action awaiting the confirmation modal.
    confirm: Option<ConfirmAction>,
    /// Last known vertical scroll offset of the fight list, so PgUp/PgDn can
    /// page relative to the current position.
    list_scroll_offset: f32,
    /// When set, the fight list is scrolled back to the top on the next render
    /// (used to reset scroll position when the tab is (re)activated).
    reset_scroll_pending: bool,
    /// Transient status line shown in the toolbar after an export (message +
    /// when it was set + whether it is an error).
    status_message: Option<(String, Instant, bool)>,
    /// Combat history database path for the short-lived delete writers. Injected
    /// so the panel resolves no path itself.
    combat_db_path: std::path::PathBuf,
    loot_db_path: std::path::PathBuf,
    loot_links_slot:
        crate::async_slot::AsyncSlot<Result<HashMap<FightSelection, Vec<LootDropRecord>>, String>>,
    autocomplete_slot: crate::async_slot::AsyncSlot<Result<AutocompleteCache, String>>,
    list_slot: crate::async_slot::AsyncSlot<ListLoadResult>,
    selections_slot: crate::async_slot::AsyncSlot<SelectionsLoadResult>,
    list_request_id: u64,
    in_flight_list_query: Option<CombatFilterKey>,
    selections_request_id: u64,
    next_cursor: Option<FightCardCursor>,
    use_cursor_paging: bool,
    load_more_pending: bool,
    pending_select_all: bool,
    loot_links_retry_at: Option<Instant>,
    loot_links_pending_retry: bool,
    autocomplete_retry_at: Option<Instant>,
    last_combat_rev: Option<u64>,
    last_loot_rev: Option<u64>,
    pending_combat_mutated: bool,
}

/// Stable identity for the active Combat History filters. Unlike [`FightQuery`],
/// this stores the [`DateFilter`] itself rather than resolved millisecond
/// bounds so relative ranges (`Today`, `ThisWeek`, `ThisMonth`) compare equal
/// across frames while async queries are in flight or paginating.
#[derive(Debug, Clone, PartialEq, Eq)]
struct CombatFilterKey {
    text: Option<String>,
    dungeon: Option<String>,
    boss_object_type: Option<i32>,
    char_id: Option<i32>,
    player_name: Option<String>,
    participant_count: Option<i64>,
    date: DateFilter,
    groups: std::collections::HashSet<&'static str>,
    filter_lone_fighter: bool,
    filter_last_hero: bool,
    filter_most_damage_taken: bool,
    filter_close_calls: bool,
}

type ListLoadResult = Result<
    (
        u64,
        u64,
        u64,
        CombatFilterKey,
        bool,
        bool,
        Vec<FightSummary>,
        Option<FightCardCursor>,
        bool,
    ),
    String,
>;
type SelectionsLoadResult = Result<(u64, CombatFilterKey, Vec<FightSelection>), String>;

impl Default for CombatHistoryPanel {
    fn default() -> Self {
        Self {
            summaries: Vec::new(),
            loot_links: HashMap::new(),
            selected: None,
            detail: None,
            encounter: None,
            expanded_phases: std::collections::HashSet::new(),
            search: String::new(),
            filter_dungeon: None,
            filter_boss: None,
            filter_char: None,
            filter_player: None,
            filter_player_count: None,
            filter_date: DateFilter::AllTime,
            date_menu_open: false,
            last_poll: None,
            needs_refresh: true,
            loaded_limit: PAGE_SIZE,
            has_more: false,
            last_query: None,
            last_refresh_failed: false,
            show_dmg: true,
            show_hits: true,
            show_damage_taken: true,
            show_damage_blocked: true,
            show_guarded_pct: false,
            show_hits_taken: false,
            show_performance: false,
            detail_scroll_offset: 0.0,
            detail_scroll_delta: None,
            autocomplete: AutocompleteCache::default(),
            search_popup_open: false,
            search_selected_index: None,
            search_prev_text: String::new(),
            filter_groups: std::collections::HashSet::new(),
            filter_lone_fighter: false,
            filter_last_hero: false,
            filter_most_damage_taken: false,
            filter_close_calls: false,
            tooltip_catalogs: HashMap::new(),
            selected_for_delete: std::collections::HashSet::new(),
            filtered_selection: Vec::new(),
            confirm: None,
            list_scroll_offset: 0.0,
            reset_scroll_pending: false,
            status_message: None,
            combat_db_path: std::path::PathBuf::new(),
            loot_db_path: std::path::PathBuf::new(),
            loot_links_slot: crate::async_slot::AsyncSlot::new(),
            autocomplete_slot: crate::async_slot::AsyncSlot::new(),
            list_slot: crate::async_slot::AsyncSlot::new(),
            selections_slot: crate::async_slot::AsyncSlot::new(),
            list_request_id: 0,
            in_flight_list_query: None,
            selections_request_id: 0,
            next_cursor: None,
            use_cursor_paging: false,
            load_more_pending: false,
            pending_select_all: false,
            loot_links_retry_at: None,
            loot_links_pending_retry: false,
            autocomplete_retry_at: None,
            last_combat_rev: None,
            last_loot_rev: None,
            pending_combat_mutated: false,
        }
    }
}

impl CombatHistoryPanel {
    pub fn new() -> Self {
        Self::default()
    }

    /// Bind the combat and loot history database paths used by short-lived
    /// delete writers and background query workers.
    pub fn set_database_paths(
        &mut self,
        combat_db_path: std::path::PathBuf,
        loot_db_path: std::path::PathBuf,
    ) {
        self.combat_db_path = combat_db_path;
        self.loot_db_path = loot_db_path;
    }

    /// Block until any background reader threads exit and close their SQLite
    /// handles (required before Windows account deletion).
    pub fn drain_background_readers(&mut self) {
        self.loot_links_slot.drain();
        self.autocomplete_slot.drain();
        self.list_slot.drain();
        self.selections_slot.drain();
    }

    /// Filter the list to a specific character and open the list view. Invoked
    /// from a character card's "View boss fights" entry.
    pub fn view_character_fights(&mut self, char_id: i32, char_name: String) {
        self.filter_char = Some((char_id, char_name));
        self.selected = None;
        self.detail = None;
        self.encounter = None;
        self.needs_refresh = true;
    }

    pub fn open_fight(&mut self, selection: FightSelection) {
        self.filter_dungeon = None;
        self.filter_boss = None;
        self.filter_char = None;
        self.filter_player = None;
        self.filter_player_count = None;
        self.filter_groups.clear();
        self.search.clear();
        self.search_prev_text.clear();
        self.filter_date = DateFilter::AllTime;
        self.selected = Some(selection);
        self.detail = None;
        self.encounter = None;
        self.expanded_phases.clear();
        self.needs_refresh = true;
    }

    /// Apply a player filter selected by clicking a participant's icon in a
    /// detail view: filter the list to that IGN and return to the list.
    fn apply_player_click(&mut self, name: String, icon: i32, tex1: u32, tex2: u32) {
        self.filter_player = Some((name, icon, tex1, tex2));
        self.selected = None;
        self.detail = None;
        self.encounter = None;
        self.expanded_phases.clear();
        self.needs_refresh = true;
    }

    /// Move the opened card to its neighbour in the current filtered list
    /// (`delta` of -1 = previous, +1 = next). No-op at the list boundaries or
    /// when the current selection is not part of the filtered set.
    fn navigate_selection(&mut self, delta: i32) {
        let Some(cur) = self.selected.clone() else {
            return;
        };
        if let Some(idx) = self.summaries.iter().position(|s| s.selection() == cur) {
            let new_idx = idx as i32 + delta;
            if new_idx >= 0 && (new_idx as usize) < self.summaries.len() {
                self.selected = Some(self.summaries[new_idx as usize].selection());
                self.detail = None;
                self.encounter = None;
                self.expanded_phases.clear();
            }
            return;
        }
        let Some(idx) = self.filtered_selection.iter().position(|s| *s == cur) else {
            return;
        };
        let new_idx = idx as i32 + delta;
        if new_idx < 0 || new_idx as usize >= self.filtered_selection.len() {
            return;
        }
        self.selected = Some(self.filtered_selection[new_idx as usize].clone());
        self.detail = None;
        self.encounter = None;
        self.expanded_phases.clear();
    }

    /// Whether the opened card has a previous/next neighbour in the filtered
    /// list, driving the enabled state of the navigation buttons.
    fn selection_neighbours(&self) -> (bool, bool) {
        if let Some(cur) = self.selected.as_ref() {
            if let Some(i) = self.summaries.iter().position(|s| s.selection() == *cur) {
                return (i > 0, i + 1 < self.summaries.len());
            }
        }
        let idx = self
            .selected
            .as_ref()
            .and_then(|cur| self.filtered_selection.iter().position(|s| s == cur));
        match idx {
            Some(i) => (i > 0, i + 1 < self.filtered_selection.len()),
            None => (false, false),
        }
    }

    /// Reset the fight list back to the top on the next render. Called when the
    /// Combat History tab is (re)activated so it always opens on the most recent
    /// entries instead of inheriting a stale scroll position.
    pub fn reset_scroll(&mut self) {
        self.reset_scroll_pending = true;
    }

    /// Re-read the stored fight cards on the next render, keeping the current
    /// selection in place. Invoked when a card changes without a new fight being
    /// recorded (a loot bag completing an escaped fight or an encounter run),
    /// which the fight-count poll cannot see. The open detail/encounter records
    /// are dropped so they are re-hydrated and the flipped outcome shows
    /// immediately.
    pub fn invalidate_cards(&mut self) {
        self.detail = None;
        self.encounter = None;
        self.needs_refresh = true;
    }

    /// Force the list to reload from the database on the next render and drop
    /// any cached view/selection state. Invoked when the Combat History
    /// database is mutated from outside the panel (e.g. the settings-tab
    /// "Delete logs of all boss fights" action).
    pub fn request_reload(&mut self) {
        self.selected = None;
        self.detail = None;
        self.encounter = None;
        self.selected_for_delete.clear();
        self.filtered_selection.clear();
        self.autocomplete.loaded = false;
        self.autocomplete_retry_at = None;
        self.autocomplete_slot.cancel();
        self.loot_links_retry_at = None;
        self.loot_links_pending_retry = false;
        self.loot_links_slot.cancel();
        self.list_slot.cancel();
        self.in_flight_list_query = None;
        self.selections_slot.cancel();
        self.next_cursor = None;
        self.use_cursor_paging = false;
        self.load_more_pending = false;
        self.pending_select_all = false;
        self.loaded_limit = PAGE_SIZE;
        self.last_query = None;
        self.needs_refresh = true;
    }

    fn current_filter_key(&self) -> CombatFilterKey {
        let t = self.search.trim();
        CombatFilterKey {
            text: (!t.is_empty()).then(|| t.to_string()),
            dungeon: self.filter_dungeon.clone(),
            boss_object_type: self.filter_boss.as_ref().map(|(t, _)| *t),
            char_id: self.filter_char.as_ref().map(|(id, _)| *id),
            player_name: self.filter_player.as_ref().map(|(n, ..)| n.clone()),
            participant_count: self.filter_player_count,
            date: self.filter_date,
            groups: self.filter_groups.clone(),
            filter_lone_fighter: self.filter_lone_fighter,
            filter_last_hero: self.filter_last_hero,
            filter_most_damage_taken: self.filter_most_damage_taken,
            filter_close_calls: self.filter_close_calls,
        }
    }

    fn current_query(&self) -> FightQuery {
        let (after, before) = match self.filter_date {
            DateFilter::AllTime => (None, None),
            other => {
                let (start, end) = other.range_millis();
                (Some(start), Some(end))
            }
        };
        FightQuery {
            text: {
                let t = self.search.trim();
                if t.is_empty() {
                    None
                } else {
                    Some(t.to_string())
                }
            },
            dungeon: self.filter_dungeon.clone(),
            boss_object_type: self.filter_boss.as_ref().map(|(t, _)| *t),
            char_id: self.filter_char.as_ref().map(|(id, _)| *id),
            player_name: self.filter_player.as_ref().map(|(n, ..)| n.clone()),
            participant_count: self.filter_player_count,
            after,
            before,
            groups: if self.filter_groups.is_empty() {
                None
            } else {
                Some(self.filter_groups.iter().map(|s| s.to_string()).collect())
            },
            filter_lone_fighter: self.filter_lone_fighter,
            filter_last_hero: self.filter_last_hero,
            filter_most_damage_taken: self.filter_most_damage_taken,
            filter_close_calls: self.filter_close_calls,
        }
    }

    fn reload(
        &mut self,
        db: &CombatDatabase,
        loot_db: Option<&LootDatabase>,
        egui_ctx: Option<&egui::Context>,
    ) -> bool {
        let filter_key = self.current_filter_key();
        let query = self.current_query();
        if query
            .groups
            .as_ref()
            .is_some_and(|g| g.len() == 1 && g[0] == NO_GROUPS_KEY)
        {
            self.summaries.clear();
            self.filtered_selection.clear();
            self.has_more = false;
            self.next_cursor = None;
            self.load_more_pending = false;
            self.last_query = Some(filter_key);
            self.rebuild_loot_links(loot_db, egui_ctx);
            return true;
        }
        // A new filter/search/date starts the window fresh at one page; a poll or
        // scroll-triggered grow keeps the (possibly enlarged) window.
        if self.last_query.as_ref() != Some(&filter_key) {
            self.loaded_limit = PAGE_SIZE;
            self.next_cursor = None;
            self.load_more_pending = false;
            self.filtered_selection.clear();
        }
        if db.history_cards_ready().unwrap_or(false) {
            let append = self.load_more_pending && self.last_query.as_ref() == Some(&filter_key);
            let cursor = if append { self.next_cursor } else { None };
            return match db.list_fights_cursor(&query, cursor, PAGE_SIZE) {
                Ok((list, next_cursor, has_more)) => {
                    if append {
                        self.summaries.extend(list);
                    } else {
                        self.summaries = list;
                    }
                    self.next_cursor = next_cursor;
                    self.use_cursor_paging = true;
                    self.has_more = has_more;
                    self.load_more_pending = false;
                    self.last_query = Some(filter_key);
                    self.rebuild_loot_links(loot_db, egui_ctx);
                    true
                }
                Err(e) => {
                    self.load_more_pending = false;
                    tracing::warn!("[COMBAT] list_fights_cursor failed: {}", e);
                    false
                }
            };
        }
        match db.list_fights(&query, self.loaded_limit) {
            Ok(list) => {
                // A full window means more rows may exist past what we loaded.
                self.has_more = list.len() as i64 >= self.loaded_limit;
                self.summaries = list;
                self.use_cursor_paging = false;
                self.next_cursor = None;
                self.load_more_pending = false;
                self.last_query = Some(filter_key);
                self.rebuild_loot_links(loot_db, egui_ctx);
                true
            }
            Err(e) => {
                // Keep the prior list on a transient query error (R5/R6).
                tracing::warn!("[COMBAT] list_fights failed: {}", e);
                false
            }
        }
    }

    fn dispatch_list_load(
        &mut self,
        filter_key: CombatFilterKey,
        query: FightQuery,
        append: bool,
        cursor: Option<FightCardCursor>,
        limit: i64,
        combat_rev: u64,
        loot_rev: u64,
        egui_ctx: &egui::Context,
    ) {
        self.list_request_id = self.list_request_id.wrapping_add(1);
        let req_id = self.list_request_id;
        self.in_flight_list_query = Some(filter_key.clone());
        let path = self.combat_db_path.clone();
        self.list_slot
            .spawn("combat-history-list", egui_ctx.clone(), move || {
                let db = CombatDatabase::open_reader_at(&path)
                    .map_err(|e| format!("open combat reader failed: {e}"))?;
                if db.history_cards_ready().unwrap_or(false) {
                    let (rows, next_cursor, has_more) = db
                        .list_fights_cursor(&query, cursor, PAGE_SIZE)
                        .map_err(|e| format!("list_fights_cursor failed: {e}"))?;
                    Ok((
                        req_id,
                        combat_rev,
                        loot_rev,
                        filter_key,
                        append,
                        true,
                        rows,
                        next_cursor,
                        has_more,
                    ))
                } else {
                    let rows = db
                        .list_fights(&query, limit)
                        .map_err(|e| format!("list_fights failed: {e}"))?;
                    let has_more = rows.len() as i64 >= limit;
                    Ok((
                        req_id, combat_rev, loot_rev, filter_key, false, false, rows, None,
                        has_more,
                    ))
                }
            });
    }

    fn dispatch_selections_load(
        &mut self,
        filter_key: CombatFilterKey,
        query: FightQuery,
        egui_ctx: &egui::Context,
    ) {
        self.selections_request_id = self.selections_request_id.wrapping_add(1);
        let req_id = self.selections_request_id;
        let path = self.combat_db_path.clone();
        self.selections_slot
            .spawn("combat-history-selections", egui_ctx.clone(), move || {
                let db = CombatDatabase::open_reader_at(&path)
                    .map_err(|e| format!("open combat reader failed: {e}"))?;
                let selections = db
                    .selections_matching(&query)
                    .map_err(|e| format!("selections_matching failed: {e}"))?;
                Ok((req_id, filter_key, selections))
            });
    }

    /// Build the batched loot-link queries from the current fight summaries.
    fn build_loot_link_queries(
        summaries: &[FightSummary],
    ) -> (
        Vec<(FightSelection, i64, i64)>,
        Vec<(i32, Vec<i32>, i64, i64)>,
    ) {
        let mut fights: Vec<(FightSelection, i64, i64)> = Vec::new();
        let mut queries: Vec<(i32, Vec<i32>, i64, i64)> = Vec::new();
        for summary in summaries {
            if summary.map_seed == 0 {
                continue;
            }
            let is_encounter = summary.encounter_run_id.is_some();
            if !is_encounter && !summary.killed {
                continue;
            }
            let mut boss_types: Vec<i32> = summary
                .killed_bosses
                .iter()
                .map(|(object_type, _)| *object_type)
                .filter(|object_type| *object_type > 0)
                .collect();
            if boss_types.is_empty() {
                if !summary.killed || summary.boss_object_type <= 0 {
                    continue;
                }
                boss_types.push(summary.boss_object_type);
            }
            boss_types.sort_unstable();
            boss_types.dedup();
            if boss_types.is_empty() {
                continue;
            }
            for chest in boss_types
                .iter()
                .filter_map(|t| realmhound_core::assets::loot_emitter_for_boss(*t))
                .collect::<Vec<_>>()
            {
                boss_types.push(chest);
            }
            for family in boss_types
                .iter()
                .map(|t| realmhound_core::assets::boss_loot_family(*t))
                .collect::<Vec<_>>()
            {
                boss_types.extend(family);
            }
            boss_types.sort_unstable();
            boss_types.dedup();

            let time_lo = summary.started_at - LOOT_LINK_PRE_MS;
            let time_hi = summary.ended_at + LOOT_LINK_POST_MS;
            fights.push((summary.selection(), summary.started_at, summary.ended_at));
            queries.push((summary.map_seed, boss_types, time_lo, time_hi));
        }
        (fights, queries)
    }

    fn assign_batched_loot_links(
        fights: &[(FightSelection, i64, i64)],
        per_fight_drops: Vec<Vec<LootDropRecord>>,
    ) -> HashMap<FightSelection, Vec<LootDropRecord>> {
        let mut candidates: Vec<(usize, LootDropRecord)> = Vec::new();
        for (fi, drops) in per_fight_drops.into_iter().enumerate() {
            for drop in drops {
                candidates.push((fi, drop));
            }
        }
        if candidates.is_empty() {
            return HashMap::new();
        }
        let windows: Vec<(i64, i64)> = fights.iter().map(|(_, s, e)| (*s, *e)).collect();
        let assign_input: Vec<(usize, i64, i64)> = candidates
            .iter()
            .map(|(fi, drop)| (*fi, drop.id, drop.timestamp))
            .collect();
        let chosen = assign_drops_exclusive(&windows, &assign_input);

        let mut links: HashMap<FightSelection, Vec<LootDropRecord>> = HashMap::new();
        let mut seen: HashSet<i64> = HashSet::new();
        for (fi, drop) in candidates {
            if chosen.get(&drop.id) != Some(&fi) {
                continue;
            }
            if !seen.insert(drop.id) {
                continue;
            }
            links.entry(fights[fi].0.clone()).or_default().push(drop);
        }
        links
    }

    /// Rebuild the fight->loot correlation cache using batched SQLite queries
    /// on a background thread (with synchronous batched fallback for in-memory tests).
    fn rebuild_loot_links(
        &mut self,
        loot_db: Option<&LootDatabase>,
        egui_ctx: Option<&egui::Context>,
    ) {
        let Some(loot_db) = loot_db else {
            self.loot_links.clear();
            self.loot_links_retry_at = None;
            self.loot_links_pending_retry = false;
            self.loot_links_slot.cancel();
            return;
        };
        let (fights, queries) = Self::build_loot_link_queries(&self.summaries);
        if queries.is_empty() {
            self.loot_links.clear();
            self.loot_links_retry_at = None;
            self.loot_links_pending_retry = false;
            self.loot_links_slot.cancel();
            return;
        }
        if !self.loot_db_path.as_os_str().is_empty() {
            if let Some(ctx) = egui_ctx {
                let path = self.loot_db_path.clone();
                self.loot_links_retry_at = None;
                self.loot_links_pending_retry = false;
                self.loot_links_slot
                    .spawn("combat-loot-links", ctx.clone(), move || {
                        let reader = LootDatabase::open_reader_at(&path)
                            .map_err(|e| format!("open loot reader failed: {e}"))?;
                        let per_fight = reader
                            .find_drops_for_runs(&queries)
                            .map_err(|e| format!("find_drops_for_runs failed: {e}"))?;
                        Ok(Self::assign_batched_loot_links(&fights, per_fight))
                    });
                return;
            }
        }
        match loot_db.find_drops_for_runs(&queries) {
            Ok(per_fight) => {
                self.loot_links = Self::assign_batched_loot_links(&fights, per_fight);
                self.loot_links_retry_at = None;
                self.loot_links_pending_retry = false;
            }
            Err(e) => tracing::warn!("[COMBAT] find_drops_for_runs failed: {}", e),
        }
    }

    /// Load distinct bosses/dungeons for autocomplete lazily (only when search
    /// is open/active), offloaded to a background thread when backed by disk.
    fn load_autocomplete(&mut self, db: &CombatDatabase, egui_ctx: &egui::Context) {
        if self.autocomplete.loaded || !(self.search_popup_open || !self.search.is_empty()) {
            return;
        }
        if let Some(retry_at) = self.autocomplete_retry_at {
            let now = Instant::now();
            if retry_at > now {
                egui_ctx.request_repaint_after(retry_at.saturating_duration_since(now));
                return;
            }
            self.autocomplete_retry_at = None;
        }
        if !self.combat_db_path.as_os_str().is_empty() {
            if self.autocomplete_slot.is_pending() {
                return;
            }
            let path = self.combat_db_path.clone();
            self.autocomplete_slot
                .spawn("combat-autocomplete", egui_ctx.clone(), move || {
                    let reader = CombatDatabase::open_reader_at(&path)
                        .map_err(|e| format!("open combat reader failed: {e}"))?;
                    let mut cache = AutocompleteCache::default();
                    cache.dungeons = reader
                        .distinct_dungeons()
                        .map_err(|e| format!("distinct_dungeons failed: {e}"))?;
                    cache.bosses = reader
                        .distinct_bosses()
                        .map_err(|e| format!("distinct_bosses failed: {e}"))?;
                    cache.players = reader
                        .distinct_players()
                        .map_err(|e| format!("distinct_players failed: {e}"))?;
                    cache.participant_counts = reader
                        .distinct_participant_counts()
                        .map_err(|e| format!("distinct_participant_counts failed: {e}"))?;
                    cache.loaded = true;
                    Ok(cache)
                });
            return;
        }
        if let Ok(d) = db.distinct_dungeons() {
            self.autocomplete.dungeons = d;
        }
        if let Ok(b) = db.distinct_bosses() {
            self.autocomplete.bosses = b;
        }
        if let Ok(p) = db.distinct_players() {
            self.autocomplete.players = p;
        }
        if let Ok(c) = db.distinct_participant_counts() {
            self.autocomplete.participant_counts = c;
        }
        self.autocomplete.loaded = true;
    }

    /// Refresh when `DataRevisions` advance or an explicit reload was requested.
    /// Zero SQLite polling on idle frames.
    fn maybe_refresh(
        &mut self,
        db: &CombatDatabase,
        loot_db: Option<&LootDatabase>,
        data_revs: crate::panels::DataRevisions,
        egui_ctx: &egui::Context,
    ) {
        const BG_RETRY_BACKOFF: std::time::Duration = std::time::Duration::from_secs(2);
        realmhound_core::prof_scope!("combat_db_refresh");

        if let Some(result) = self.loot_links_slot.poll() {
            match result {
                Ok(links) => {
                    self.loot_links = links;
                    self.loot_links_retry_at = None;
                    self.loot_links_pending_retry = false;
                }
                Err(e) => {
                    tracing::warn!("[COMBAT] {e}; preserving cached loot links and retrying");
                    self.loot_links_retry_at = Some(Instant::now() + BG_RETRY_BACKOFF);
                    self.loot_links_pending_retry = true;
                    egui_ctx.request_repaint_after(BG_RETRY_BACKOFF);
                }
            }
        }
        if let Some(result) = self.autocomplete_slot.poll() {
            match result {
                Ok(cache) => {
                    self.autocomplete = cache;
                    self.autocomplete_retry_at = None;
                }
                Err(e) => {
                    tracing::warn!("[COMBAT] {e}; preserving cached autocomplete and retrying");
                    self.autocomplete_retry_at = Some(Instant::now() + BG_RETRY_BACKOFF);
                    egui_ctx.request_repaint_after(BG_RETRY_BACKOFF);
                }
            }
        }

        if let Some(result) = self.list_slot.poll() {
            self.in_flight_list_query = None;
            match result {
                Ok((
                    req_id,
                    fetched_combat_rev,
                    fetched_loot_rev,
                    filter_key,
                    append,
                    used_cursor,
                    rows,
                    next_cursor,
                    has_more,
                )) => {
                    if req_id == self.list_request_id && filter_key == self.current_filter_key() {
                        if append {
                            self.summaries.extend(rows);
                        } else {
                            self.summaries = rows;
                        }
                        self.use_cursor_paging = used_cursor;
                        self.next_cursor = next_cursor;
                        self.has_more = has_more;
                        self.load_more_pending = false;
                        self.last_query = Some(filter_key);
                        self.last_refresh_failed = false;
                        self.last_combat_rev = Some(fetched_combat_rev);
                        self.last_loot_rev = Some(fetched_loot_rev);
                        // Only clear needs_refresh if no newer mutation arrived while in flight.
                        if fetched_combat_rev == data_revs.combat {
                            self.needs_refresh = false;
                        }
                        self.rebuild_loot_links(loot_db, Some(egui_ctx));
                    }
                }
                Err(e) => {
                    self.load_more_pending = false;
                    self.last_refresh_failed = true;
                    self.last_poll = Some(Instant::now());
                    tracing::warn!("[COMBAT] async list load failed: {e}");
                }
            }
        }
        if let Some(result) = self.selections_slot.poll() {
            match result {
                Ok((req_id, filter_key, selections)) => {
                    if req_id == self.selections_request_id
                        && filter_key == self.current_filter_key()
                    {
                        if self.pending_select_all {
                            self.selected_for_delete.extend(selections.iter().cloned());
                            self.pending_select_all = false;
                        }
                        self.filtered_selection = selections;
                    } else {
                        self.pending_select_all = false;
                    }
                }
                Err(e) => {
                    self.pending_select_all = false;
                    tracing::warn!("[COMBAT] async selections_matching failed: {e}");
                }
            }
        }

        let combat_changed = self.last_combat_rev != Some(data_revs.combat);
        let loot_changed = self.last_loot_rev != Some(data_revs.loot);
        if combat_changed {
            self.needs_refresh = true;
            self.load_more_pending = false;
            self.next_cursor = None;
            self.pending_select_all = false;
            self.autocomplete.loaded = false;
            self.autocomplete_retry_at = None;
            self.autocomplete_slot.cancel();
            self.filtered_selection.clear();
        }
        self.load_autocomplete(db, egui_ctx);

        let poll_due = self
            .last_poll
            .map(|t| t.elapsed().as_millis() >= POLL_INTERVAL_MS)
            .unwrap_or(true);

        if self.needs_refresh {
            if self.last_refresh_failed && !poll_due {
                return;
            }
            let filter_key = self.current_filter_key();
            let query = self.current_query();
            if query
                .groups
                .as_ref()
                .is_some_and(|g| g.len() == 1 && g[0] == NO_GROUPS_KEY)
            {
                self.list_slot.cancel();
                self.in_flight_list_query = None;
                self.selections_slot.cancel();
                self.summaries.clear();
                self.filtered_selection.clear();
                self.has_more = false;
                self.next_cursor = None;
                self.load_more_pending = false;
                self.pending_select_all = false;
                self.last_query = Some(filter_key);
                self.needs_refresh = false;
                self.last_refresh_failed = false;
                self.last_combat_rev = Some(data_revs.combat);
                self.last_loot_rev = Some(data_revs.loot);
                self.rebuild_loot_links(loot_db, Some(egui_ctx));
                return;
            }
            if !self.combat_db_path.as_os_str().is_empty() {
                if self.in_flight_list_query.as_ref() != Some(&filter_key) {
                    let is_same_query = self.last_query.as_ref() == Some(&filter_key);
                    if !is_same_query {
                        self.loaded_limit = PAGE_SIZE;
                        self.next_cursor = None;
                        self.load_more_pending = false;
                        self.pending_select_all = false;
                        self.filtered_selection.clear();
                    }
                    let append = self.load_more_pending && self.use_cursor_paging && is_same_query;
                    let cursor = if append { self.next_cursor } else { None };
                    self.dispatch_list_load(
                        filter_key,
                        query,
                        append,
                        cursor,
                        self.loaded_limit,
                        data_revs.combat,
                        data_revs.loot,
                        egui_ctx,
                    );
                }
                return;
            }
            let ok = self.reload(db, loot_db, Some(egui_ctx));
            self.last_refresh_failed = !ok;
            if ok {
                self.needs_refresh = false;
                self.last_combat_rev = Some(data_revs.combat);
                self.last_loot_rev = Some(data_revs.loot);
            } else {
                self.last_poll = Some(Instant::now());
            }
            return;
        }

        if loot_changed {
            self.last_loot_rev = Some(data_revs.loot);
            self.rebuild_loot_links(loot_db, Some(egui_ctx));
        } else if self.loot_links_pending_retry {
            if let Some(retry_at) = self.loot_links_retry_at {
                let now = Instant::now();
                if retry_at <= now {
                    self.rebuild_loot_links(loot_db, Some(egui_ctx));
                } else {
                    egui_ctx.request_repaint_after(retry_at.saturating_duration_since(now));
                }
            }
        }
    }

    /// Apply a chosen search suggestion as a boss/dungeon filter and reset the
    /// search box + popup state.
    fn apply_search_result(&mut self, result: SearchResult) {
        match result {
            SearchResult::Boss { object_type, name } => {
                self.filter_boss = Some((object_type, name));
            }
            SearchResult::Dungeon { name, .. } => {
                self.filter_dungeon = Some(name);
            }
            SearchResult::Player {
                name,
                icon_id,
                tex1,
                tex2,
            } => {
                self.filter_player = Some((name, icon_id, tex1, tex2));
            }
            SearchResult::PlayerCount { count } => {
                self.filter_player_count = Some(count);
            }
        }
        self.search.clear();
        self.search_prev_text.clear();
        self.search_popup_open = false;
        self.search_selected_index = None;
        self.needs_refresh = true;
    }

    fn has_filters(&self) -> bool {
        self.filter_dungeon.is_some()
            || self.filter_boss.is_some()
            || self.filter_char.is_some()
            || self.filter_player.is_some()
            || self.filter_player_count.is_some()
            || !self.filter_groups.is_empty()
            || !self.search.trim().is_empty()
    }
}

/// Format a millisecond duration as `m:ss`.
fn fmt_duration(ms: i64) -> String {
    let secs = (ms.max(0)) / 1000;
    format!("{}:{:02}", secs / 60, secs % 60)
}

/// Render the active participant-count filter as a removable pill with a
/// people glyph (mirrors `render_filter_pill`, but text-only since a count has
/// no sprite). Returns true when the close button is clicked.
fn render_count_pill(ui: &mut egui::Ui, count: i64) -> bool {
    const H: f32 = 20.0;
    const LEFT_PAD: f32 = 6.0;
    const GAP: f32 = 6.0; // text -> ×
    const X_W: f32 = 10.0;
    const RIGHT_PAD: f32 = 6.0;

    // Single atomic widget so the wrapping filter bar can measure and fold it
    // instead of overflowing. Clicking removes the player-count filter.
    let font = egui::FontId::proportional(11.0);
    let text = format!("👥 {count}");
    let galley = ui
        .painter()
        .layout_no_wrap(text, font.clone(), Color32::WHITE);
    let text_w = galley.size().x;
    let width = LEFT_PAD + text_w + GAP + X_W + RIGHT_PAD;

    let (rect, resp) = ui.allocate_exact_size(egui::vec2(width, H), egui::Sense::click());
    let hovered = resp.hovered();
    let clicked = resp.clicked();
    if hovered {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }

    ui.painter().rect_filled(
        rect,
        egui::CornerRadius::same(4),
        Color32::from_rgb(40, 60, 50),
    );

    let text_pos = egui::pos2(
        rect.left() + LEFT_PAD,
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

    resp.on_hover_text("Remove player-count filter");
    clicked
}

/// Format an integer with thousands separators (e.g. `128,000`).
fn fmt_thousands(n: i64) -> String {
    let neg = n < 0;
    let digits = n.unsigned_abs().to_string();
    let mut out = String::new();
    let len = digits.len();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (len - i) % 3 == 0 {
            out.push(',');
        }
        out.push(c);
    }
    if neg {
        format!("-{out}")
    } else {
        out
    }
}

/// Format an epoch-ms timestamp in the local timezone.
fn fmt_time(ms: i64) -> String {
    match Local.timestamp_millis_opt(ms).single() {
        Some(dt) => dt.format("%Y-%m-%d %H:%M").to_string(),
        None => "-".to_string(),
    }
}

/// Human label + color for a provenance badge.
fn provenance_badge(p: DamageProvenance) -> (&'static str, Color32) {
    match p {
        DamageProvenance::Observed => ("Observed", Color32::from_rgb(120, 200, 120)),
        DamageProvenance::PartiallyObserved => {
            ("Partially observed", Color32::from_rgb(220, 190, 90))
        }
        DamageProvenance::SelfComputed => ("Self-computed", Color32::from_rgb(120, 200, 120)),
        DamageProvenance::SelfPartial => ("Partial", Color32::from_rgb(220, 190, 90)),
        DamageProvenance::SelfPending => ("Pending", Color32::from_rgb(180, 150, 90)),
        DamageProvenance::SelfReconciled => ("Reconciled", Color32::from_rgb(120, 200, 120)),
        DamageProvenance::SelfServerReconciled => ("Reconciled", Color32::from_rgb(120, 200, 120)),
        DamageProvenance::SelfEstimated => ("Estimated", Color32::from_rgb(220, 190, 90)),
        DamageProvenance::Unresolved => ("Unresolved", Color32::GRAY),
    }
}

fn provenance_tooltip(p: DamageProvenance) -> &'static str {
    match p {
        DamageProvenance::Observed => {
            "Summed from server damage packets while this player was visible."
        }
        DamageProvenance::PartiallyObserved => {
            "Some ally damage was dealt before the local player arrived to the \
             boss fight and wasn't recorded."
        }
        DamageProvenance::SelfComputed => {
            "The game never sends your own damage in any packet - it's recomputed \
             here from the map seed, your weapon, stats, and the target's defense. \
             Every hit was resolved, though the total may still differ slightly \
             from in-game."
        }
        DamageProvenance::SelfPartial => {
            "The game never sends your own damage in any packet, so it's recomputed \
             here. Some of your hits couldn't be matched to a shot (a capture gap, \
             or you joined mid-fight), so this is a lower bound - your real damage \
             was higher."
        }
        DamageProvenance::SelfPending => {
            "The game never sends your own damage in any packet, and it couldn't be \
             recomputed for this fight (missing map seed or weapon data). Hit count \
             only."
        }
        DamageProvenance::SelfReconciled => {
            "You were the only attacker and the boss was fully killed, so its entire \
             HP loss is your damage. Some of it (server-fired ability or summon \
             projectiles) never arrives in any packet, so the unaccounted remainder \
             is credited to you to match the boss's HP exactly."
        }
        DamageProvenance::SelfServerReconciled => {
            "The game never sends your own damage in any packet, but in this solo \
             fight the server re-broadcast your hits with the owner hidden. That \
             gives an exact total for your direct damage, which is used here in \
             place of the approximate recomputed figure."
        }
        DamageProvenance::SelfEstimated => {
            "The game never sends your own damage in any packet, so it's recomputed \
             here. Some of your hits couldn't be matched to a shot, so their damage \
             was estimated from the average of the hits that were - an approximation, \
             not an exact total."
        }
        DamageProvenance::Unresolved => {
            "Attacker could not be resolved to a named player (out of range or minion)."
        }
    }
}

fn damage_taken_tooltip(p: DamageTakenProvenance) -> &'static str {
    match p {
        DamageTakenProvenance::Observed => {
            "Summed from server damage packets while this player was visible - \
             exact, post-defense damage they took from the boss/enemies."
        }
        DamageTakenProvenance::Estimated => {
            "The game never sends your own damage taken in any packet - it's \
             recomputed here from each enemy projectile's damage and your defense \
             stat. Approximate."
        }
        DamageTakenProvenance::Partial => {
            "Recomputed here from enemy projectiles and your defense, but at least \
             one incoming hit couldn't be valued (uncorrelated bullet or unknown \
             defense), so this is a lower bound - you actually took more."
        }
    }
}

/// Fall back to the appearance recorded on the fight's local participant when
/// the live account cache no longer has the character (e.g. a character deleted
/// from the roster, or one from another account), so the card icon keeps its
/// skin and dyes instead of reverting to the plain class sprite. Returns `None`
/// when there is nothing custom to draw (no skin and no dyes), letting the
/// caller render the default class sprite.
fn stored_char_visuals(fight: &FightSummary) -> Option<(i32, u32, u32)> {
    if fight.local_skin_id <= 0 && fight.local_tex1 == 0 && fight.local_tex2 == 0 {
        return None;
    }
    let icon_id = if fight.local_skin_id > 0 {
        fight.local_skin_id
    } else {
        fight.local_object_type.unwrap_or(0)
    };
    if icon_id == 0 {
        return None;
    }
    Some((icon_id, fight.local_tex1, fight.local_tex2))
}

/// Sentinel key stored in `filter_groups` to represent the explicit "None"
/// state (hide every group). An empty set means "all groups", so a real key is
/// needed to distinguish "none" from "all".
const NO_GROUPS_KEY: &str = "__none__";

/// A sprite toggle button for one boss group, styled like the loot filter bar.
/// `filter_groups` uses "empty == all groups" semantics, so an empty set shows
/// every button as enabled.
fn group_filter_button(
    ui: &mut egui::Ui,
    ctx: &mut PanelContext,
    group: BossGroup,
    filter_groups: &mut std::collections::HashSet<&'static str>,
    tooltip_catalogs: &mut HashMap<BossGroup, Vec<CatalogEntry>>,
    needs_refresh: &mut bool,
) {
    let key = group.as_str();
    let enabled = filter_groups.is_empty() || filter_groups.contains(key);

    let size = egui::vec2(20.0, 20.0);
    let (rect, response) = ui.allocate_exact_size(size, egui::Sense::click());
    if ui.is_rect_visible(rect) {
        let drawn = ctx
            .sprite_renderer
            .draw_sprite_in_rect(ui, group.sprite_id(), rect);
        if !drawn {
            ui.painter()
                .rect_filled(rect, 2.0, Color32::from_rgb(55, 55, 60));
        }
        if enabled {
            ui.painter().rect_stroke(
                rect,
                2.0,
                egui::Stroke::new(1.0_f32, Color32::WHITE),
                egui::StrokeKind::Outside,
            );
        } else {
            ui.painter().rect_filled(
                rect.expand(2.0),
                2.0,
                Color32::from_rgba_unmultiplied(0, 0, 0, 180),
            );
        }
    }

    // Tooltip: group name + every boss in the group, each with a sprite.
    // Build lazily, then retain it for subsequent hover frames.
    let response = if response.hovered() {
        let bosses = tooltip_catalogs
            .entry(group)
            .or_insert_with(|| group.catalog_bosses());
        response.hover_tip_ui(|ui| {
            ui.label(RichText::new(group.label()).strong());
            ui.add_space(2.0);
            if bosses.is_empty() {
                ui.label(RichText::new("No bosses in this group").italics().weak());
            } else {
                // Lay bosses out in fixed-height columns rather than a ScrollArea:
                // a ScrollArea inside a hover tooltip fights the tooltip's auto-size
                // (it shrinks on each re-hover) and can't be scrolled anyway. Columns
                // grow the tooltip horizontally so even 100+ minibosses all fit.
                const COL_ROWS: usize = 18;
                ui.horizontal_top(|ui| {
                    for chunk in bosses.chunks(COL_ROWS) {
                        ui.vertical(|ui| {
                            for entry in chunk {
                                ui.horizontal(|ui| {
                                    for otype in &entry.sprite_ids {
                                        let (r, _) = ui.allocate_exact_size(
                                            egui::vec2(16.0, 16.0),
                                            egui::Sense::hover(),
                                        );
                                        let sid = realmhound_core::assets::normalize_train_sprite(
                                            *otype,
                                            &entry.name,
                                        );
                                        ctx.sprite_renderer.draw_sprite_in_rect(ui, sid, r);
                                    }
                                    ui.label(&entry.name);
                                });
                            }
                        });
                        ui.add_space(10.0);
                    }
                });
            }
        })
    } else {
        response
    };

    if response.clicked() {
        // Expand the "all" shorthand before turning one off.
        if filter_groups.is_empty() {
            for g in BossGroup::ALL {
                filter_groups.insert(g.as_str());
            }
        }
        if enabled {
            filter_groups.remove(key);
        } else {
            filter_groups.insert(key);
        }
        filter_groups.remove(NO_GROUPS_KEY);
        // A full real-key set is equivalent to "all"; normalize to empty.
        if BossGroup::ALL
            .iter()
            .all(|g| filter_groups.contains(g.as_str()))
        {
            filter_groups.clear();
        } else if filter_groups.is_empty() {
            // Deselecting the last group means "show none", not "show all"
            // (empty set) -- mark it explicitly so the list stays empty.
            filter_groups.insert(NO_GROUPS_KEY);
        }
        *needs_refresh = true;
    }
}

impl CombatHistoryPanel {
    fn render_list(&mut self, ui: &mut egui::Ui, ctx: &mut PanelContext) {
        realmhound_core::prof_scope!("combat_list_render");
        let shadcn = ctx.shadcn;

        // The date-range dropdown popup paints over the cards this frame while it
        // is open; capture that before the band toggles the state.
        let date_menu_open = self.date_menu_open;

        // --- Search + filter band ---
        shadcn.header_band(ui, shadcn.secondary_header_fill(), |ui| {
            shadcn.band_row_wrapped(ui, |ui| {
                // "Select" toggle: always available. It
                // reflects whether every entry in the current (optionally
                // filtered) list is selected. Clicking when not all are selected
                // selects the whole current list; clicking when all are selected
                // clears the ENTIRE selection -- including entries hidden by a
                // filter that has since been reset, which would otherwise be
                // impossible to find and de-select.
                let all_selected = if !self.filtered_selection.is_empty() {
                    self.filtered_selection
                        .iter()
                        .all(|s| self.selected_for_delete.contains(s))
                } else {
                    !self.has_more
                        && !self.summaries.is_empty()
                        && self
                            .summaries
                            .iter()
                            .all(|s| self.selected_for_delete.contains(&s.selection()))
                };
                let mut select_all = all_selected;
                if ui.checkbox(&mut select_all, "Select").changed() {
                    if all_selected {
                        self.selected_for_delete.clear();
                        self.pending_select_all = false;
                    } else if !self.filtered_selection.is_empty() {
                        let filtered = self.filtered_selection.clone();
                        self.selected_for_delete.extend(filtered);
                    } else if !self.combat_db_path.as_os_str().is_empty() {
                        self.pending_select_all = true;
                        let filter_key = self.current_filter_key();
                        let query = self.current_query();
                        self.dispatch_selections_load(filter_key, query, ui.ctx());
                    } else if let Some(db) = ctx.combat_database {
                        if let Ok(sels) = db.selections_matching(&self.current_query()) {
                            self.selected_for_delete.extend(sels.iter().cloned());
                            self.filtered_selection = sels;
                        }
                    }
                }
                shadcn.band_divider(ui);

                // Date-range filter (mirrors Loot History).
                ui.label("Date Range:");
                let old_date = self.filter_date;
                let mut date_key = Some(
                    match self.filter_date {
                        DateFilter::Today => "today",
                        DateFilter::ThisWeek => "week",
                        DateFilter::ThisMonth => "month",
                        DateFilter::AllTime => "all",
                        DateFilter::Custom { .. } => "custom",
                    }
                    .to_string(),
                );
                let was_menu_open = self.date_menu_open;
                let date_resp = shadcn.sel(
                    ui,
                    "combat_date_filter",
                    &mut date_key,
                    120.0,
                    &[
                        ("today", "Today"),
                        ("week", "This Week"),
                        ("month", "This Month"),
                        ("all", "All Time"),
                        ("custom", "Custom"),
                    ],
                );
                // Mirror the dropdown's open state: the trigger toggles it, and it
                // closes on option select (keyboard), Escape, or any click that is
                // not on the trigger itself (option pick / outside click).
                if date_resp.clicked() {
                    self.date_menu_open = !was_menu_open;
                } else if date_resp.changed() {
                    self.date_menu_open = false;
                } else if was_menu_open {
                    let escaped = ui.input(|i| i.key_pressed(egui::Key::Escape));
                    let clicked_away = ui.input(|i| i.pointer.any_click());
                    if escaped || clicked_away {
                        self.date_menu_open = false;
                    }
                }
                if let Some(key) = &date_key {
                    self.filter_date = match key.as_str() {
                        "today" => DateFilter::Today,
                        "week" => DateFilter::ThisWeek,
                        "month" => DateFilter::ThisMonth,
                        "all" => DateFilter::AllTime,
                        "custom" => {
                            if matches!(self.filter_date, DateFilter::Custom { .. }) {
                                self.filter_date
                            } else {
                                let today = Local::now().date_naive();
                                DateFilter::Custom {
                                    start: today - chrono::Duration::days(30),
                                    end: today,
                                }
                            }
                        }
                        _ => DateFilter::AllTime,
                    };
                }
                if let DateFilter::Custom { mut start, mut end } = self.filter_date {
                    shadcn.date_range_picker(ui, "combat_hist_range", &mut start, &mut end);
                    self.filter_date = DateFilter::Custom { start, end };
                }
                if old_date != self.filter_date {
                    self.needs_refresh = true;
                }
                shadcn.band_divider(ui);

                // Reset the keyboard selection whenever the query text changes.
                if self.search != self.search_prev_text {
                    self.search_selected_index = None;
                    self.search_prev_text = self.search.clone();
                }

                ui.label("🔍");
                let resp = ui.add(
                    egui::TextEdit::singleline(&mut self.search)
                        .id_source("combat_search_box")
                        .desired_width(230.0)
                        .hint_text("Search boss, dungeon or player..."),
                );
                if resp.changed() {
                    self.needs_refresh = true;
                }
                if resp.has_focus() && !self.search.trim().is_empty() {
                    self.search_popup_open = true;
                }
                let enter_pressed =
                    resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));

                if !self.search.is_empty() && shadcn.btn(ui, "×").clicked() {
                    self.search.clear();
                    self.search_popup_open = false;
                    self.search_selected_index = None;
                    self.needs_refresh = true;
                }

                // Build the suggestion list (bosses first, then dungeons) from
                // the cached distinct values, filtered by the current query.
                let search_lower = self.search.trim().to_lowercase();
                let mut results: Vec<SearchResult> = Vec::new();
                if !search_lower.is_empty() {
                    // Names of reskinned encounters matching the query under
                    // *either* their base or seasonal name, so searching "Grand
                    // Sphinx" surfaces the "Withered Sphinx" tag and vice versa.
                    let alias_matches: Vec<String> =
                        realmhound_core::assets::encounter_alias_names_matching(&self.search);
                    let portal_map = get_dungeon_portal_map();
                    for (object_type, name) in self
                        .autocomplete
                        .bosses
                        .iter()
                        .filter(|(_, n)| {
                            n.to_lowercase().contains(&search_lower)
                                || alias_matches.iter().any(|a| a.eq_ignore_ascii_case(n))
                        })
                        .take(8)
                    {
                        results.push(SearchResult::Boss {
                            object_type: *object_type,
                            name: name.clone(),
                        });
                    }
                    for dungeon in self
                        .autocomplete
                        .dungeons
                        .iter()
                        .filter(|d| d.to_lowercase().contains(&search_lower))
                        .take(8)
                    {
                        let icon_id = portal_map.get_portal_id(dungeon).unwrap_or(0);
                        let display_name = portal_map.normalize_dungeon_name(dungeon);
                        results.push(SearchResult::Dungeon {
                            name: dungeon.clone(),
                            icon_id,
                            display_name,
                        });
                    }
                    for (name, icon_id, tex1, tex2) in self
                        .autocomplete
                        .players
                        .iter()
                        .filter(|(n, ..)| n.to_lowercase().contains(&search_lower))
                        .take(8)
                    {
                        results.push(SearchResult::Player {
                            name: name.clone(),
                            icon_id: *icon_id,
                            tex1: *tex1,
                            tex2: *tex2,
                        });
                    }
                    // Player-count suggestions: only when the query is all
                    // digits, offer DB counts whose decimal form starts with the
                    // typed digits (people-glyph rows).
                    if search_lower.chars().all(|c| c.is_ascii_digit()) {
                        for count in self
                            .autocomplete
                            .participant_counts
                            .iter()
                            .filter(|c| c.to_string().starts_with(&search_lower))
                            .take(8)
                        {
                            results.push(SearchResult::PlayerCount { count: *count });
                        }
                    }
                }
                let total_results = results.len();

                // Enter applies the selected (or first) suggestion.
                if enter_pressed && self.search_popup_open && total_results > 0 {
                    let idx = self.search_selected_index.unwrap_or(0);
                    if let Some(result) = results.get(idx).cloned() {
                        self.apply_search_result(result);
                    }
                }

                // Arrow-key navigation / Escape while the field is focused.
                if self.search_popup_open && resp.has_focus() && total_results > 0 {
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

                // Render the suggestion popup anchored under the text box.
                if self.search_popup_open && !search_lower.is_empty() {
                    let popup_id = ui.make_persistent_id("combat_search_popup");
                    let popup_pos = resp.rect.left_bottom() + egui::vec2(0.0, 2.0);
                    egui::Area::new(popup_id)
                        .fixed_pos(popup_pos)
                        .order(egui::Order::Foreground)
                        .show(ui.ctx(), |ui| {
                            egui::Frame::popup(ui.style()).show(ui, |ui| {
                                ui.set_min_width(240.0);
                                ui.set_max_height(300.0);
                                egui::ScrollArea::vertical().max_height(280.0).show(ui, |ui| {
                                    if results.is_empty() {
                                        ui.label(
                                            RichText::new("No matches found")
                                                .italics()
                                                .color(Color32::GRAY),
                                        );
                                    } else {
                                        let mut last_category: Option<&str> = None;
                                        for (idx, result) in results.iter().enumerate() {
                                            let category = match result {
                                                SearchResult::Boss { .. } => "Bosses",
                                                SearchResult::Dungeon { .. } => "Dungeons",
                                                SearchResult::Player { .. } => "Players",
                                                SearchResult::PlayerCount { .. } => "Player count",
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
                                                self.search_selected_index == Some(idx);
                                            let (icon_id, char_dyes, text): (
                                                i32,
                                                Option<(u32, u32)>,
                                                String,
                                            ) = match result {
                                                SearchResult::Boss { object_type, name } => {
                                                    (*object_type, None, name.clone())
                                                }
                                                SearchResult::Dungeon {
                                                    icon_id,
                                                    display_name,
                                                    ..
                                                } => (*icon_id, None, display_name.clone()),
                                                SearchResult::Player { name, icon_id, tex1, tex2 } => {
                                                    (*icon_id, Some((*tex1, *tex2)), name.clone())
                                                }
                                                SearchResult::PlayerCount { count } => {
                                                    (0, None, format!("👥 {count}"))
                                                }
                                            };
                                            let mut clicked = false;
                                            ui.horizontal(|ui| {
                                                let (rect, _) = ui.allocate_exact_size(
                                                    egui::vec2(20.0, 20.0),
                                                    egui::Sense::hover(),
                                                );
                                                if let Some((tex1, tex2)) = char_dyes {
                                                    if !ctx.sprite_renderer.draw_dyed_outlined_character_sprite(
                                                        ui, icon_id, rect, 6, tex1, tex2,
                                                    ) && icon_id > 0 {
                                                        ctx.sprite_renderer
                                                            .draw_sprite_in_rect(ui, icon_id, rect);
                                                    }
                                                } else if icon_id > 0 {
                                                    // Fit oversized boss/portal art (e.g. Ancient
                                                    // Kaiju, Oryx the Mad God 3) to the row box,
                                                    // matching the active filter pill.
                                                    ctx.sprite_renderer
                                                        .draw_outlined_sprite_in_rect_filled(ui, icon_id, rect);
                                                }
                                                let r = ui.add(
                                                    egui::Button::new(text).selected(is_selected),
                                                );
                                                if is_selected {
                                                    r.scroll_to_me(Some(egui::Align::Center));
                                                }
                                                if r.clicked() {
                                                    clicked = true;
                                                }
                                            });
                                            if clicked {
                                                self.apply_search_result(result.clone());
                                            }
                                        }
                                    }
                                });
                            });
                        });

                    // Close the popup when clicking outside the text field.
                    if ui.input(|i| i.pointer.any_click()) && !resp.has_focus() {
                        self.search_popup_open = false;
                        self.search_selected_index = None;
                    }
                }

                // --- Divider, then group filter + batch-delete controls ---
                shadcn.band_divider(ui);
                // Group filter: one sprite toggle per boss group.
                for group in BossGroup::ALL {
                    group_filter_button(
                        ui,
                        ctx,
                        group,
                        &mut self.filter_groups,
                        &mut self.tooltip_catalogs,
                        &mut self.needs_refresh,
                    );
                }
                if shadcn
                    .btn_small(ui, RichText::new("All").small())
                    .hover_tip("Show all groups")
                    .clicked()
                {
                    self.filter_groups.clear();
                    self.needs_refresh = true;
                }
                if shadcn
                    .btn_small(ui, RichText::new("None").small())
                    .hover_tip("Hide all groups")
                    .clicked()
                {
                    // A single non-existent key hides every real group without
                    // matching anything (empty would mean "all").
                    self.filter_groups.clear();
                    self.filter_groups.insert(NO_GROUPS_KEY);
                    self.needs_refresh = true;
                }

                shadcn.band_divider(ui);

                // Secret-stat toggle filters (union). Same size as All/None; the
                // border is tinted to match the character-sprite glow colour, and
                // an accent wash marks the active state.
                let stat_filter_toggle =
                    |ui: &mut egui::Ui,
                     on: bool,
                     label: &str,
                     tip: &str,
                     accent: Color32,
                     base_tint: Option<Color32>|
                     -> bool {
                        let resp = shadcn.btn_small(ui, RichText::new(label).small()).hover_tip(tip);
                        if let Some(t) = base_tint {
                            ui.painter().rect_filled(resp.rect, 3.0, t);
                        }
                        if on {
                            let wash = Color32::from_rgba_unmultiplied(
                                accent.r(),
                                accent.g(),
                                accent.b(),
                                55,
                            );
                            ui.painter().rect_filled(resp.rect, 3.0, wash);
                        }
                        ui.painter().rect_stroke(
                            resp.rect,
                            3.0,
                            egui::Stroke::new(if on { 2.0_f32 } else { 1.0_f32 }, accent),
                            egui::StrokeKind::Outside,
                        );
                        resp.clicked()
                    };
                if stat_filter_toggle(
                    ui,
                    self.filter_lone_fighter,
                    "Lone Fighter",
                    "Show only fights where your character finished a challenging boss solo",
                    crate::rendering::sprite_renderer::LONE_FIGHTER_GLOW,
                    None,
                ) {
                    self.filter_lone_fighter = !self.filter_lone_fighter;
                    self.needs_refresh = true;
                }
                if stat_filter_toggle(
                    ui,
                    self.filter_last_hero,
                    "Last Hero",
                    "Show only fights where your character was the last survivor to finish a challenging boss",
                    crate::rendering::sprite_renderer::LAST_HERO_GLOW,
                    None,
                ) {
                    self.filter_last_hero = !self.filter_last_hero;
                    self.needs_refresh = true;
                }
                if stat_filter_toggle(
                    ui,
                    self.filter_most_damage_taken,
                    "Beaten Up",
                    "Show only fights where your character took the most damage of the group during a challenging boss",
                    crate::rendering::sprite_renderer::MOST_DAMAGE_TAKEN_GLOW,
                    None,
                ) {
                    self.filter_most_damage_taken = !self.filter_most_damage_taken;
                    self.needs_refresh = true;
                }
                if stat_filter_toggle(
                    ui,
                    self.filter_close_calls,
                    "Dangerously Low",
                    "Show only fights where your character had at least one close call",
                    Color32::from_rgb(255, 0, 0),
                    Some(Color32::from_rgba_unmultiplied(255, 0, 0, 45)),
                ) {
                    self.filter_close_calls = !self.filter_close_calls;
                    self.needs_refresh = true;
                }

                // Batch-delete control. Per-card checkboxes are
                // always visible; deletion acts on the current selection. The
                // filtered-delete flow is now: filter -> Select filtered ->
                // Delete selected.
                let n = self.selected_for_delete.len();
                if self
                    .status_message
                    .as_ref()
                    .is_some_and(|(_, time, _)| time.elapsed().as_secs() >= 5)
                {
                    self.status_message = None;
                }
                if n > 0 || self.status_message.is_some() {
                    shadcn.band_divider(ui);
                }

                if n > 0 && shadcn.btn(ui, format!("Delete selected ({n})")).clicked() {
                    let sels: Vec<FightSelection> =
                        self.selected_for_delete.iter().cloned().collect();
                    self.confirm = Some(ConfirmAction::DeleteSelected(sels));
                }

                if n > 0 {
                    let resp = shadcn
                        .btn(ui, format!("Export selected ({n})"))
                        .hover_tip(
                            "Save selected fights to a JSON file. The file contains account and \
                             player names for investigation.",
                        );
                    if resp.clicked() {
                        let sels: Vec<FightSelection> =
                            self.selected_for_delete.iter().cloned().collect();
                        self.export_selected(ctx, &sels);
                    }
                }

                if let Some((msg, _, is_err)) = &self.status_message {
                    let color = if *is_err { Color32::LIGHT_RED } else { Color32::GREEN };
                    ui.label(RichText::new(msg).color(color));
                }

                let has_filter_chips = self.filter_dungeon.is_some()
                    || self.filter_boss.is_some()
                    || self.filter_char.is_some()
                    || self.filter_player.is_some()
                    || self.filter_player_count.is_some();
                if has_filter_chips {
                    shadcn.band_divider(ui);
                }

                // Active filter chips (icon + name pills, matching Loot History).
                let portal_map = get_dungeon_portal_map();
                if let Some(dungeon) = self.filter_dungeon.clone() {
                    let icon = portal_map.get_portal_id(&dungeon).unwrap_or(0);
                    let label = portal_map.normalize_dungeon_name(&dungeon);
                    if ctx.sprite_renderer.render_filter_pill(
                        ui,
                        icon,
                        &label,
                        Color32::from_rgb(40, 50, 70),
                    ) {
                        self.filter_dungeon = None;
                        self.needs_refresh = true;
                    }
                }
                if let Some((boss_type, name)) = self.filter_boss.clone() {
                    if ctx.sprite_renderer.render_filter_pill(
                        ui,
                        boss_type,
                        &name,
                        Color32::from_rgb(60, 40, 80),
                    ) {
                        self.filter_boss = None;
                        self.needs_refresh = true;
                    }
                }
                if let Some((char_id, name)) = self.filter_char.clone() {
                    let (icon, tex1, tex2) = crate::panels::character_appearance(&ctx.account_data, char_id)
                        .unwrap_or((0, 0, 0));
                    if ctx.sprite_renderer.render_filter_pill_character(
                        ui,
                        icon,
                        tex1,
                        tex2,
                        &name,
                        Color32::from_rgb(40, 60, 50),
                    ) {
                        self.filter_char = None;
                        self.needs_refresh = true;
                    }
                }
                if let Some((name, icon, tex1, tex2)) = self.filter_player.clone() {
                    if ctx.sprite_renderer.render_filter_pill_character(
                        ui,
                        icon,
                        tex1,
                        tex2,
                        &name,
                        Color32::from_rgb(40, 60, 50),
                    ) {
                        self.filter_player = None;
                        self.needs_refresh = true;
                    }
                }
                if let Some(count) = self.filter_player_count {
                    if render_count_pill(ui, count) {
                        self.filter_player_count = None;
                        self.needs_refresh = true;
                    }
                }
            });
        });
        // Bottom edge of the header band (where its divider is drawn) plus the
        // normal inter-widget gap = top of the list area. Used to clip the
        // scrolling list so rows can't paint up over the band's divider.
        // NOTE: use the cursor, not `ui.min_rect()`, which for a panel spans the
        // whole panel and would collapse the clip to a thin bottom strip.
        let list_clip_top = ui.cursor().top();

        // Render the confirm dialog before the empty-state early return so a
        // pending delete still resolves once the list becomes empty.
        self.render_confirm_modal(ui, ctx);

        if self.summaries.is_empty() {
            if self.has_filters() || !matches!(self.filter_date, DateFilter::AllTime) {
                // Fights exist but the current filters hide them all.
                empty_state(
                    ui,
                    "All entries hidden by filters",
                    Some("Adjust the filter bar above to show your recorded fights."),
                );
            } else {
                empty_state_lines(
                    ui,
                    "No boss fights recorded yet",
                    &[
                        "All types of boss fights are recorded by default and will show up here",
                        "Selected boss categories can be excluded from tracking in the Settings menu",
                    ],
                );
            }
            return;
        }

        let assets = get_asset_manager();
        let mut open_fight: Option<FightSelection> = None;
        let mut set_dungeon: Option<String> = None;
        let mut set_boss: Option<(i32, String)> = None;
        let mut set_char: Option<(i32, String)> = None;
        let mut delete_fight: Option<FightSelection> = None;
        let mut toggle_select: Option<FightSelection> = None;

        // PgUp/PgDn/Home/End navigation: only when no text field (search box)
        // has focus, so typing in the search bar is unaffected. Pages by ~90% of
        // the viewport; Home/End jump to the top/bottom of the list.
        let text_focused = ui.ctx().memory(|m| m.focused()).is_some();
        let page = (ui.available_height() * 0.9).max(CARD_HEIGHT);
        // Bottom-most valid offset. Kept in range so the virtualized list below
        // never derives an out-of-bounds row index from the offset.
        let max_scroll =
            (self.summaries.len() as f32 * (CARD_HEIGHT + 4.0) - ui.available_height()).max(0.0);
        let scroll_override = if self.reset_scroll_pending {
            self.reset_scroll_pending = false;
            Some(0.0)
        } else if text_focused {
            None
        } else {
            ui.input(|i| {
                if i.key_pressed(egui::Key::Home) {
                    return Some(0.0);
                }
                if i.key_pressed(egui::Key::End) {
                    return Some(max_scroll);
                }
                let mut delta = 0.0_f32;
                if i.key_pressed(egui::Key::PageDown) {
                    delta += page;
                }
                if i.key_pressed(egui::Key::PageUp) {
                    delta -= page;
                }
                if delta != 0.0 {
                    Some((self.list_scroll_offset + delta).max(0.0))
                } else {
                    None
                }
            })
        };

        let mut area = ScrollArea::vertical()
            .id_salt("combat_history_fight_list")
            .auto_shrink([false, false]);
        if let Some(offset) = scroll_override {
            area = area.vertical_scroll_offset(offset);
        }
        // When a popup (the date-range combo dropdown or the search suggestion
        // list) is open above the cards, clicks/hovers land on the popup, not the
        // card beneath it. The combo popup is painted on a raw layer and does not
        // register an interactable area, so pair the area check with our own
        // tracked dropdown state. Frame-global, so it is hoisted out of the row
        // callback.
        let pointer_over_popup = ui.ctx().is_pointer_over_area() || date_menu_open;
        // Virtualize: fold the per-card 4px lead into the pitch passed to
        // show_rows (which adds item_spacing.y itself) so only the visible cards
        // are built while scroll math and card positions stay pixel-correct.
        let row_pitch = CARD_HEIGHT + 4.0;
        let area_out = crate::virtual_list::show(
            area,
            ui,
            row_pitch,
            self.summaries.len(),
            |ui| {
                // Clip the list so scrolled rows disappear beneath the header
                // band instead of painting over its bottom divider.
                let clipped = ui
                    .clip_rect()
                    .intersect(egui::Rect::everything_below(list_clip_top));
                ui.set_clip_rect(clipped);
            },
            |ui, fight_idx| {
                let fight = &self.summaries[fight_idx];
                ui.add_space(4.0);

                // Allocate the card background FIRST so it sits beneath the inner
                // icons in the interaction z-order; the icons (rendered into the
                // child UI afterwards) therefore win overlapping clicks, and the
                // card only receives clicks on its empty areas (-> open detail).
                let full_width = ui.available_width();
                let (card_rect, card_resp) = ui
                    .allocate_exact_size(egui::vec2(full_width, CARD_HEIGHT), egui::Sense::click());
                ui.painter()
                    .rect_filled(card_rect, 6.0, ctx.shadcn.secondary_header_fill());

                // Symmetric padding so the content is vertically centered with
                // equal top and bottom margins.
                let content_rect = egui::Rect::from_min_max(
                    card_rect.min + egui::vec2(10.0, 8.0),
                    card_rect.max - egui::vec2(10.0, 8.0),
                );
                let mut cui = ui.new_child(
                    egui::UiBuilder::new()
                        .max_rect(content_rect)
                        .layout(egui::Layout::left_to_right(egui::Align::Center)),
                );
                let cui = &mut cui;
                // The boss/dungeon name labels sit on top of the clickable card.
                // egui selectable labels would otherwise swallow clicks over the
                // text (opening details only worked on empty areas), so disable
                // text selection inside the card body.
                cui.style_mut().interaction.selectable_labels = false;

                // Tracks whether any filterable sub-icon is hovered, so the
                // card-level "View fight details" tooltip is suppressed there
                // (the icon's own "Click to filter" tooltip takes over instead).
                let mut icon_hovered = false;

                // Multi-select checkbox, left-most (always shown).
                {
                    let sel = fight.selection();
                    let mut checked = self.selected_for_delete.contains(&sel);
                    if cui.checkbox(&mut checked, "").changed() {
                        toggle_select = Some(sel);
                    }
                    cui.add_space(4.0);
                }

                // Date/time on the far left (Loot History style: monospace).
                cui.label(
                    RichText::new(fmt_time(fight.started_at))
                        .monospace()
                        .size(12.0)
                        .color(Color32::from_gray(160)),
                );
                cui.add_space(6.0);

                // Dungeon portal icon (click -> dungeon filter).
                let portal_map = get_dungeon_portal_map();
                let portal_id = portal_map.get_portal_id(&fight.dungeon).unwrap_or(0);
                let (rect, resp) =
                    cui.allocate_exact_size(egui::vec2(32.0, 32.0), egui::Sense::click());
                if portal_id > 0 {
                    ctx.sprite_renderer
                        .draw_outlined_sprite_in_rect(cui, portal_id, rect);
                }
                if resp.hovered() {
                    icon_hovered = true;
                    cui.painter().rect_stroke(
                        rect,
                        3.0,
                        egui::Stroke::new(2.0_f32, Color32::from_rgb(100, 150, 200)),
                        egui::StrokeKind::Outside,
                    );
                    cui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                }
                let dungeon_label = portal_map.normalize_dungeon_name(&fight.dungeon);
                let dungeon_title = dungeon_display_name(
                    portal_map,
                    &fight.dungeon,
                    RunModes {
                        leisurely: fight.leisurely,
                        petless: fight.petless,
                        hard_mode: fight.shatters_hm || fight.spectral_hm,
                    },
                );
                if resp
                    .hover_tip(format!("{}\n(Click to filter)", dungeon_label))
                    .clicked()
                {
                    set_dungeon = Some(fight.dungeon.clone());
                }

                // Boss portrait (click -> boss filter).
                let (brect, bresp) =
                    cui.allocate_exact_size(egui::vec2(32.0, 32.0), egui::Sense::click());
                if fight.display_object_type != 0 {
                    draw_boss_sprite(
                        ctx.sprite_renderer,
                        cui,
                        fight.display_object_type,
                        fight.shatters_hm,
                        brect,
                    );
                }
                if bresp.hovered() {
                    icon_hovered = true;
                    cui.painter().rect_stroke(
                        brect,
                        3.0,
                        egui::Stroke::new(2.0_f32, Color32::from_rgb(150, 100, 200)),
                        egui::StrokeKind::Outside,
                    );
                    cui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                }
                // On combined dungeon cards `boss_name` is the dungeon headline;
                // prefer the actual boss matching the portrait's object type.
                let boss_display = fight
                    .killed_bosses
                    .iter()
                    .find(|(t, _)| *t == fight.display_object_type)
                    .map(|(_, n)| n.clone())
                    .unwrap_or_else(|| fight.boss_name.clone());
                if bresp
                    .hover_tip(format!("{}\n(Click to filter)", boss_display))
                    .clicked()
                    && fight.display_object_type != 0
                {
                    set_boss = Some((fight.display_object_type, boss_display.clone()));
                }

                // Character sprite (moved to the left, same size as the portal
                // and boss). Order: Dungeon, Main Boss, Character. Click -> char
                // filter. A fixed 32x32 slot is always reserved so text lines up
                // across cards even when the character is unknown.
                let vis =
                    crate::panels::character_appearance(&ctx.account_data, fight.local_char_id)
                        .or_else(|| stored_char_visuals(fight));
                let ot = fight.local_object_type.unwrap_or(0);
                let (crect, cresp) =
                    cui.allocate_exact_size(egui::vec2(32.0, 32.0), egui::Sense::click());
                if let Some((icon, t1, t2)) = vis {
                    let overlay = (fight.local_close_calls > 0)
                        .then(|| Color32::from_rgba_unmultiplied(255, 0, 0, 128));
                    // Secret-stat halo precedence: gold "Lone fighter" > purple
                    // "Last hero standing" > red "Most damage taken".
                    let glow = if fight.lone_fighter {
                        Some(crate::rendering::sprite_renderer::LONE_FIGHTER_GLOW)
                    } else if fight.last_hero_standing {
                        Some(crate::rendering::sprite_renderer::LAST_HERO_GLOW)
                    } else if fight.most_damage_taken {
                        Some(crate::rendering::sprite_renderer::MOST_DAMAGE_TAKEN_GLOW)
                    } else {
                        None
                    };
                    if let Some(glow_color) = glow {
                        ctx.sprite_renderer
                            .draw_dyed_outlined_character_sprite_glow(
                                cui, icon, crect, 8, t1, t2, glow_color, 7, overlay,
                            );
                    } else if let Some(ov) = overlay {
                        // Close-call sprite (no secret-stat halo): red contour to
                        // match the red overlay.
                        ctx.sprite_renderer
                            .draw_dyed_outlined_character_sprite_colored_outline(
                                cui,
                                icon,
                                crect,
                                8,
                                t1,
                                t2,
                                Some(ov),
                                Color32::from_rgb(255, 0, 0),
                            );
                    } else {
                        ctx.sprite_renderer
                            .draw_dyed_outlined_character_sprite_overlay(
                                cui, icon, crect, 8, t1, t2, None,
                            );
                    }
                } else if ot != 0 {
                    ctx.sprite_renderer
                        .draw_outlined_sprite_in_rect(cui, ot, crect);
                }
                if fight.local_char_id != 0 && (vis.is_some() || ot != 0) {
                    if cresp.hovered() {
                        icon_hovered = true;
                        cui.painter().rect_stroke(
                            crect,
                            3.0,
                            egui::Stroke::new(2.0_f32, Color32::from_rgb(100, 200, 150)),
                            egui::StrokeKind::Outside,
                        );
                        cui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                    }
                    let base_icon = vis.map(|(i, _, _)| i).unwrap_or(ot);
                    let cname = ctx
                        .labels
                        .get(&fight.local_char_id)
                        .cloned()
                        .or_else(|| assets.object_name(base_icon))
                        .unwrap_or_else(|| "Character".to_string());
                    if cresp
                        .hover_tip(format!("{}\n(Click to filter)", cname))
                        .clicked()
                    {
                        set_char = Some((fight.local_char_id, cname));
                    }
                }

                cui.add_space(6.0);

                // Participant count in a fixed-width slot (fits up to 3 digits)
                // so the text block starts at the same x on every card. The
                // icon+number are centered within the slot.
                cui.allocate_ui_with_layout(
                    egui::vec2(48.0, 32.0),
                    egui::Layout::centered_and_justified(egui::Direction::LeftToRight),
                    |ui| {
                        let count_color = if fight.flawless {
                            Color32::from_gray(110)
                        } else {
                            Color32::from_gray(200)
                        };
                        ui.label(
                            RichText::new(format!("👥 {}", fight.participant_count))
                                .size(16.0)
                                .strong()
                                .color(count_color),
                        );
                    },
                );

                cui.add_space(4.0);

                // Right-aligned meta: only the delete button now. Reserve its slot
                // (plus a right margin so the scrollbar never overlaps it) before
                // the text so the text fills the middle and never collides with it.
                cui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.add_space(12.0);
                    let (drect, dresp) =
                        ui.allocate_exact_size(egui::vec2(22.0, 22.0), egui::Sense::click());
                    let del_hovered = dresp.hovered();
                    let del_color = if del_hovered {
                        Color32::from_rgb(220, 90, 90)
                    } else {
                        Color32::from_rgb(130, 130, 130)
                    };
                    ui.painter().text(
                        drect.center(),
                        egui::Align2::CENTER_CENTER,
                        "🗑",
                        egui::FontId::proportional(14.0),
                        del_color,
                    );
                    if del_hovered {
                        icon_hovered = true;
                        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                    }
                    if dresp.hover_tip("Delete this entry").clicked() {
                        delete_fight = Some(fight.selection());
                    }

                    // Text block fills the remaining width to the left of delete.
                    ui.with_layout(egui::Layout::top_down(egui::Align::LEFT), |ui| {
                        ui.spacing_mut().item_spacing.y = 2.0;
                        // Line 1: dungeon • active time • Completed/Escaped.
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 6.0;
                            ui.label(
                                RichText::new(&dungeon_title)
                                    .size(17.0)
                                    .strong()
                                    .color(Color32::WHITE),
                            );
                            let (status_text, status_color) = if fight.killed {
                                ("Completed", Color32::from_rgb(120, 200, 120))
                            } else if fight.local_died {
                                ("Died", Color32::from_rgb(220, 90, 90))
                            } else {
                                ("Escaped", Color32::from_rgb(210, 150, 90))
                            };
                            ui.label(
                                RichText::new(format!("•  {}", fmt_duration(fight.duration_ms())))
                                    .size(13.0)
                                    .color(Color32::GRAY),
                            );
                            ui.label(RichText::new("•").size(13.0).color(Color32::GRAY));
                            ui.label(RichText::new(status_text).size(13.0).color(status_color));
                            if let Some(drops) = self.loot_links.get(&fight.selection()) {
                                if let Some(best_drop) = drops.iter().max_by_key(|drop| {
                                    drop.bag_type_enum()
                                        .map(|bag| bag.rarity_rank())
                                        .unwrap_or_default()
                                }) {
                                    ui.label(RichText::new("•").size(13.0).color(Color32::GRAY));
                                    let (rect, response) = ui.allocate_exact_size(
                                        egui::vec2(16.0, 16.0),
                                        egui::Sense::hover(),
                                    );
                                    ctx.sprite_renderer.draw_outlined_sprite_in_rect(
                                        ui,
                                        best_drop.bag_type,
                                        rect,
                                    );
                                    response
                                        .hover_tip(format!("{} loot bag(s) dropped", drops.len()));
                                }
                            }
                        });
                        // Line 2: killed boss names, comma-separated, no icons.
                        // When the Treasure crates filter is off, crate members
                        // are hidden from the card, so drop them from the line too.
                        let hide_crates = !self.filter_groups.is_empty()
                            && !self
                                .filter_groups
                                .contains(BossGroup::TreasureCrate.as_str());
                        let am = get_asset_manager();
                        let names: Vec<&str> = fight
                            .killed_bosses
                            .iter()
                            .filter(|(t, _)| !(hide_crates && am.is_treasure_crate(*t)))
                            .map(|(_, n)| n.as_str())
                            .collect();
                        let boss_line = if names.is_empty() {
                            fight.boss_name.clone()
                        } else {
                            names.join(", ")
                        };
                        ui.label(
                            RichText::new(boss_line)
                                .color(Color32::from_gray(175))
                                .size(12.5),
                        );
                    });
                });

                // Highlight the whole card border on hover with a details hint.
                if ui.rect_contains_pointer(card_rect) && !pointer_over_popup {
                    ui.painter().rect_stroke(
                        card_rect,
                        6.0,
                        egui::Stroke::new(1.5_f32, Color32::from_rgb(90, 130, 170)),
                        egui::StrokeKind::Inside,
                    );
                    // The card (and its text labels) are clickable to open details,
                    // so force the pointing-hand cursor over the whole card. This
                    // overrides the I-beam that selectable labels would otherwise
                    // show over the boss name, and the default arrow on empty areas.
                    ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                }

                // Suppress the card-level details tooltip while a sub-icon is
                // hovered so it doesn't overlap the icon's own filter tooltip.
                let card_resp = if icon_hovered {
                    card_resp
                } else {
                    card_resp.hover_tip("View fight details")
                };
                if card_resp.clicked() && !pointer_over_popup {
                    open_fight = Some(fight.selection());
                }
            },
        );
        self.list_scroll_offset = area_out.state.offset.y;

        // Load-more on demand: when the user scrolls within a couple of cards of
        // the bottom and more rows may exist, grow the window by a page and
        // reload next frame. `!needs_refresh` avoids re-triggering while a grow
        // reload is already pending.
        if self.has_more && !self.needs_refresh && !self.list_slot.is_pending() {
            let viewport = area_out.inner_rect.height();
            let remaining = area_out.content_size.y - (self.list_scroll_offset + viewport);
            if remaining <= CARD_HEIGHT * 2.0 {
                if self.use_cursor_paging && self.next_cursor.is_some() {
                    self.load_more_pending = true;
                } else {
                    self.loaded_limit += PAGE_SIZE;
                }
                self.needs_refresh = true;
                ui.ctx().request_repaint();
            }
        }

        if let Some(sel) = open_fight {
            self.selected = Some(sel);
            self.detail = None;
            self.encounter = None;
            self.expanded_phases.clear();
        }
        if let Some(d) = set_dungeon {
            self.filter_dungeon = Some(d);
            self.needs_refresh = true;
        }
        if let Some(b) = set_boss {
            self.filter_boss = Some(b);
            self.needs_refresh = true;
        }
        if let Some(c) = set_char {
            self.filter_char = Some(c);
            self.needs_refresh = true;
        }
        if let Some(sel) = delete_fight {
            // The UI holds a read-only connection; open a short-lived writer to
            // remove just this entry, then refresh the list from the reader.
            match CombatDatabase::open_writer(&self.combat_db_path) {
                Ok(mut writer) => match writer.delete_selection(&sel) {
                    Ok(()) => {
                        if self.selected.as_ref() == Some(&sel) {
                            self.selected = None;
                            self.detail = None;
                            self.encounter = None;
                        }
                        self.selected_for_delete.remove(&sel);
                        self.pending_combat_mutated = true;
                        if let Some(db) = ctx.combat_database {
                            if !self.reload(db, ctx.loot_database, Some(ui.ctx())) {
                                // Retry next tick so the deleted row does not linger.
                                self.needs_refresh = true;
                            }
                        }
                        self.autocomplete.loaded = false;
                        self.autocomplete_slot.cancel();
                    }
                    Err(e) => tracing::warn!("[COMBAT] delete_selection failed: {}", e),
                },
                Err(e) => tracing::warn!("[COMBAT] open writer for delete failed: {}", e),
            }
        }

        if let Some(sel) = toggle_select {
            if !self.selected_for_delete.remove(&sel) {
                self.selected_for_delete.insert(sel);
            }
        }
    }

    /// Loads the given selections in full, then writes them to a user-chosen
    /// JSON file. Selections are left intact so the user can export again or
    /// clean up manually.
    fn export_selected(&mut self, ctx: &mut PanelContext, selections: &[FightSelection]) {
        let Some(db) = ctx.combat_database else {
            self.status_message = Some((
                "Export failed: database unavailable".to_string(),
                Instant::now(),
                true,
            ));
            return;
        };

        let mut fights: Vec<FightRecord> = Vec::new();
        let mut encounters: Vec<EncounterRecord> = Vec::new();
        let mut failed = 0usize;
        for sel in selections {
            match sel {
                FightSelection::Single(id) => match db.fight_detail(*id) {
                    Ok(Some(rec)) => fights.push(rec),
                    Ok(None) => {
                        failed += 1;
                        tracing::warn!("[COMBAT] export: fight {id} not found");
                    }
                    Err(e) => {
                        failed += 1;
                        tracing::warn!("[COMBAT] export: load fight {id} failed: {e}");
                    }
                },
                FightSelection::Encounter(run_id) => match db.encounter_detail(run_id) {
                    Ok(Some(rec)) => encounters.push(rec),
                    Ok(None) => {
                        failed += 1;
                        tracing::warn!("[COMBAT] export: encounter {run_id} not found");
                    }
                    Err(e) => {
                        failed += 1;
                        tracing::warn!("[COMBAT] export: load encounter {run_id} failed: {e}");
                    }
                },
            }
        }

        if fights.is_empty() && encounters.is_empty() {
            self.status_message = Some((
                "Export failed: no records could be loaded".to_string(),
                Instant::now(),
                true,
            ));
            return;
        }

        let bundle = build_bundle(crate::app::VERSION, &fights, &encounters);
        let json = match serde_json::to_string_pretty(&bundle) {
            Ok(j) => j,
            Err(e) => {
                tracing::warn!("[COMBAT] export: serialize failed: {e}");
                self.status_message = Some((
                    "Export failed: could not serialize".to_string(),
                    Instant::now(),
                    true,
                ));
                return;
            }
        };

        let default_name = format!(
            "combat-export-{}.json",
            Local::now().format("%Y%m%d-%H%M%S")
        );
        let Some(path) = rfd::FileDialog::new()
            .set_file_name(&default_name)
            .add_filter("JSON", &["json"])
            .save_file()
        else {
            return;
        };

        match std::fs::write(&path, json) {
            Ok(()) => {
                let total = fights.len() + encounters.len();
                tracing::debug!(
                    "[COMBAT] exported {} fight(s) + {} encounter(s) to {}",
                    fights.len(),
                    encounters.len(),
                    realmhound_core::logging::redact_path(&path)
                );
                let noun = if total == 1 { "entry" } else { "entries" };
                let msg = if failed > 0 {
                    format!("Exported {total} {noun}; {failed} could not be loaded")
                } else {
                    format!("Exported {total} {noun}")
                };
                self.status_message = Some((msg, Instant::now(), failed > 0));
            }
            Err(e) => {
                tracing::warn!(
                    "[COMBAT] export: write {} failed: {e}",
                    realmhound_core::logging::redact_path(&path)
                );
                self.status_message = Some((format!("Export failed: {e}"), Instant::now(), true));
            }
        }
    }

    /// Renders the destructive-action confirmation dialog and, on confirm,
    /// performs the batch delete via a short-lived writer connection.
    fn render_confirm_modal(&mut self, ui: &mut egui::Ui, ctx: &mut PanelContext) {
        let Some(action) = self.confirm.clone() else {
            return;
        };
        let shadcn = ctx.shadcn;

        let (title, body) = match &action {
            ConfirmAction::DeleteSelected(sels) => (
                "Delete selected entries",
                format!("Permanently delete {} selected fight(s)?", sels.len()),
            ),
        };

        let mut do_confirm = false;
        let mut do_cancel = false;
        egui::Window::new(title)
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, egui::vec2(0.0, 0.0))
            .show(ui.ctx(), |ui| {
                ui.set_max_width(360.0);
                ui.label(body);
                ui.add_space(10.0);
                ui.horizontal(|ui| {
                    if shadcn.btn(ui, "Cancel").clicked() {
                        do_cancel = true;
                    }
                    if shadcn.button_destructive(ui, "Delete", true).clicked() {
                        do_confirm = true;
                    }
                });
            });

        if do_cancel {
            self.confirm = None;
            return;
        }
        if !do_confirm {
            return;
        }
        self.confirm = None;

        let mut writer = match CombatDatabase::open_writer(&self.combat_db_path) {
            Ok(w) => w,
            Err(e) => {
                tracing::warn!("[COMBAT] open writer for batch delete failed: {}", e);
                return;
            }
        };

        let result = match action {
            ConfirmAction::DeleteSelected(sels) => writer.delete_selections(&sels).map(|_| ()),
        };

        match result {
            Ok(()) => {
                self.selected = None;
                self.detail = None;
                self.encounter = None;
                self.selected_for_delete.clear();
                self.pending_combat_mutated = true;
                if let Some(db) = ctx.combat_database {
                    if !self.reload(db, ctx.loot_database, Some(ui.ctx())) {
                        // Reload failed this frame; force a retry next tick so
                        // deleted rows don't linger on screen.
                        self.needs_refresh = true;
                    }
                }
                self.autocomplete.loaded = false;
                self.autocomplete_slot.cancel();
            }
            Err(e) => tracing::warn!("[COMBAT] batch delete failed: {}", e),
        }
    }

    fn render_detail(&mut self, ui: &mut egui::Ui, ctx: &mut PanelContext, fight_id: i64) {
        // Hydrate the detail record on demand.
        if self.detail.as_ref().map(|f| f.id) != Some(fight_id) {
            if let Some(db) = ctx.combat_database {
                self.detail = db
                    .fight_detail(fight_id)
                    .ok()
                    .flatten()
                    .map(std::sync::Arc::new);
            }
        }

        let shadcn = ctx.shadcn;
        let clip_mode = matches!(
            ctx.clip.as_ref().map(|clip| &clip.target),
            Some(crate::image_clip::ClipTarget::CombatSingle { fight_id: id }) if *id == fight_id
        );
        let is_o3 = self
            .detail
            .as_ref()
            .is_some_and(|fight| fight.boss_object_type == O3_BOSS_TYPE);
        let (has_prev, has_next) = self.selection_neighbours();
        let mut go_back = false;
        let mut go_prev = false;
        let mut go_next = false;
        shadcn.header_band(ui, shadcn.secondary_header_fill(), |ui| {
            shadcn.band_row(ui, |ui| {
                if shadcn.btn(ui, "← Back").clicked() {
                    go_back = true;
                }
                if ui
                    .add_enabled(has_prev, egui::Button::new("<< Previous"))
                    .clicked()
                {
                    go_prev = true;
                }
                if ui
                    .add_enabled(has_next, egui::Button::new("Next >>"))
                    .clicked()
                {
                    go_next = true;
                }
                ui.checkbox(&mut self.show_dmg, "DMG");
                ui.checkbox(&mut self.show_hits, "Hits landed");
                ui.checkbox(&mut self.show_damage_taken, "Damage taken");
                ui.checkbox(&mut self.show_hits_taken, "Hits taken");
                ui.checkbox(&mut self.show_damage_blocked, "Damage blocked");
                if is_o3 {
                    ui.checkbox(&mut self.show_guarded_pct, "% of guarded dmg");
                }
                if !clip_mode {
                    ui.separator();
                    crate::image_clip::clip_button_labeled(
                        ui,
                        crate::image_clip::ClipTarget::CombatSingle { fight_id },
                        ctx.image_clip,
                    );
                }
            });
        });
        if go_back {
            self.selected = None;
            self.detail = None;
            self.encounter = None;
            return;
        }
        if go_prev {
            self.navigate_selection(-1);
            return;
        }
        if go_next {
            self.navigate_selection(1);
            return;
        }

        let Some(fight) = self.detail.clone() else {
            empty_state(ui, "Fight unavailable", None);
            return;
        };

        let mut player_click: Option<(String, i32, u32, u32)> = None;
        // The sub-tab row is the card's navigation, so it stays put while the card
        // scrolls beneath it, and it is what a reader looks for first: it sits above
        // the header (boss bar, name, fight details), which stays visible in both
        // sub-tabs, with the row's own divider between them.
        let local = fight.participants.iter().find(|p| p.is_local);
        self.render_performance_subtabs(ui, ctx, local);

        if let Some(delta) = page_scroll_delta(ui) {
            self.detail_scroll_delta = Some(delta);
        }
        let clip_offset = ctx.clip.as_ref().map(|clip| clip.offset.y).unwrap_or(0.0);
        let mut area = if clip_mode {
            ScrollArea::vertical()
                .id_salt("image_clip_combat_scroll")
                .auto_shrink([false, false])
                .scroll_bar_visibility(
                    egui::containers::scroll_area::ScrollBarVisibility::AlwaysHidden,
                )
                .vertical_scroll_offset(clip_offset)
        } else {
            ScrollArea::vertical()
                .id_salt("combat_history_fight_detail")
                .auto_shrink([false, false])
        };
        if !clip_mode {
            if let Some(delta) = self.detail_scroll_delta.take() {
                area = area.vertical_scroll_offset((self.detail_scroll_offset + delta).max(0.0));
            }
        }
        let mut clip_content_width: Option<f32> = None;
        let scroll_out = area.show(ui, |ui| {
            // --- Header: stylized boss HP bar + meta ---
            let portal_map = get_dungeon_portal_map();
            let portal_id = portal_map.get_portal_id(&fight.dungeon).unwrap_or(0);

            let bar_inset = self.draw_boss_hp_bar(
                ui,
                ctx.sprite_renderer,
                portal_id,
                fight.boss_object_type,
                fight.boss_start_hp as i64,
                fight.boss_max_hp as i64,
                fight.total_damage(),
                fight.shatters_hm,
            );

            ui.add_space(6.0);
            ui.horizontal(|ui| {
                ui.add_space(bar_inset);
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.y = 2.0;
                    ui.label(RichText::new(&fight.boss_name).size(18.0).strong());

                    // location · date time (no dot between date and time so the
                    // start time doesn't read as a duration).
                    let datetime_s = match Local.timestamp_millis_opt(fight.started_at).single() {
                        Some(dt) => dt.format("%Y-%m-%d %H:%M").to_string(),
                        None => "-".to_string(),
                    };
                    ui.label(
                        RichText::new(format!(
                            "{}  ·  {}",
                            dungeon_display_name(
                                portal_map,
                                &fight.dungeon,
                                RunModes {
                                    leisurely: fight.leisurely,
                                    petless: fight.petless,
                                    hard_mode: fight.shatters_hm || fight.spectral_hm,
                                },
                            ),
                            datetime_s,
                        ))
                        .color(Color32::GRAY),
                    );
                    draw_dungeon_mod_rows(ui, ctx.sprite_renderer, &fight.dungeon_modifiers);
                    ui.label(
                        RichText::new(format!("Duration: {}", fmt_duration(fight.duration_ms())))
                            .color(Color32::GRAY),
                    );
                    if fight.local_close_calls > 0 {
                        // A dead character keeps its last-seen appearance from the
                        // graveyard; for one missing from the cache entirely (e.g.
                        // another account's) fall back to the local participant's
                        // stored appearance so the icon keeps its skin/dyes.
                        let cc_vis = crate::panels::character_appearance(
                            &ctx.account_data,
                            fight.local_char_id,
                        )
                        .or_else(|| {
                            fight
                                .participants
                                .iter()
                                .find(|p| p.is_local)
                                .and_then(|p| {
                                    let icon_id = if p.skin_id > 0 {
                                        p.skin_id
                                    } else {
                                        p.object_type
                                    };
                                    (icon_id != 0).then_some((icon_id, p.tex1, p.tex2))
                                })
                        });
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 4.0;
                            ui.label(
                                RichText::new(format!("Close calls: {}", fight.local_close_calls))
                                    .color(Color32::GRAY),
                            );
                            if let Some((icon, t1, t2)) = cc_vis {
                                let (rect, _) = ui.allocate_exact_size(
                                    egui::vec2(20.0, 20.0),
                                    egui::Sense::hover(),
                                );
                                ctx.sprite_renderer
                                    .draw_dyed_outlined_character_sprite_colored_outline(
                                        ui,
                                        icon,
                                        rect,
                                        8,
                                        t1,
                                        t2,
                                        Some(Color32::from_rgba_unmultiplied(255, 0, 0, 128)),
                                        Color32::from_rgb(255, 0, 0),
                                    );
                            }
                        })
                        .response
                        .hover_tip(
                            "Times you dropped to 20% HP or below during this fight \
                             (deaths included).",
                        );
                    }
                    // Participants: finished / total. "Finished" means the player
                    // was still present when the fight ended (did not nexus, move
                    // out of range, or die).
                    let finished = fight
                        .participants
                        .iter()
                        .filter(|p| matches!(p.end_status, ParticipantEndStatus::Present))
                        .count();
                    let total = fight.participants.len();
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 3.0;
                        ui.label(RichText::new("Participants:").color(Color32::GRAY).small());
                        ui.label(
                            RichText::new(format!("{}", finished))
                                .color(Color32::GRAY)
                                .small(),
                        )
                        .hover_tip(
                            "Players who finished the fight (were still present \
                             when it ended).",
                        );
                        ui.label(RichText::new("/").color(Color32::GRAY).small());
                        ui.label(
                            RichText::new(format!("{}", total))
                                .color(Color32::GRAY)
                                .small(),
                        )
                        .hover_tip("Players who participated in the fight.");
                    });
                });
            });

            // The fight card header ends here. This divider is the full width of the
            // card, unlike the short ones that close the sections below it.
            ui.add_space(6.0);
            shadcn.full_width_separator(ui);
            ui.add_space(4.0);

            if self.show_performance {
                // One boss, one section: the whole card reads as a single rounded
                // box, exactly like each collapsible section of a multi-boss run.
                let width = section_divider_width(ui);
                clear_divider_rows(ui);
                let card = section_frame(ui).show(ui, |ui| {
                    ui.set_min_width(width);
                    self.render_my_performance(ui, ctx, &fight, width);
                });
                paint_divider_rows(ui, card.response.rect.shrink(CARD_PADDING));
                clip_content_width = Some(card.response.rect.width());
                return;
            }

            let (loot_x, table_width) = self.render_participant_table(
                ui,
                ctx,
                &fight.participants,
                "combat_detail_table",
                !fight.killed,
                fight.boss_object_type == O3_BOSS_TYPE,
                &mut player_click,
            );
            clip_content_width = Some(table_width);
            self.render_boss_loot(ui, ctx, &FightSelection::Single(fight_id), None, loot_x);
        });
        if clip_mode {
            if let Some(clip) = ctx.clip.as_mut() {
                clip.report.viewport_rect = scroll_out.inner_rect;
                clip.report.viewport_size = scroll_out.inner_rect.size();
                clip.report.content_size = scroll_out.content_size;
                clip.report.applied_offset = scroll_out.state.offset;
                clip.report.content_width = clip_content_width;
            }
        } else {
            self.detail_scroll_offset = scroll_out.state.offset.y;
        }
        if let Some((name, icon, tex1, tex2)) = player_click {
            self.apply_player_click(name, icon, tex1, tex2);
        }
    }

    /// Section A0: where the local player placed and what they dealt and took.
    /// This belongs to the whole card rather than to any one section, so it sits
    /// directly under the boss header, ahead of the stats it summarises.
    fn render_summary_section(
        &self,
        ui: &mut egui::Ui,
        fight: &FightRecord,
        local: &ParticipantRecord,
        rank: usize,
        total: usize,
        dpm: f64,
        denom_label: &str,
        divider_w: f32,
    ) {
        ui.add_space(10.0);
        section_header(ui, "Summary");
        ui.add_space(4.0);
        egui::Grid::new("my_performance_summary")
            .num_columns(2)
            .spacing([18.0, 4.0])
            .show(ui, |ui| {
                let pct = |part: i64, whole: i64| -> String {
                    if whole <= 0 {
                        "-".to_string()
                    } else {
                        format!("{:.1}%", part.max(0) as f64 * 100.0 / whole as f64)
                    }
                };
                let row = |ui: &mut egui::Ui, label: &str, value: String| {
                    ui.label(RichText::new(label).color(Color32::GRAY));
                    ui.label(RichText::new(value).strong());
                    ui.end_row();
                };
                // The figure is bright; what qualifies it -- a share of the boss, a
                // provenance, a rate's basis -- is dimmed grey beside it, so the
                // number is what the eye lands on.
                let row_notes = |ui: &mut egui::Ui, label: &str, value: String, notes: String| {
                    ui.label(RichText::new(label).color(Color32::GRAY));
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 6.0;
                        ui.label(RichText::new(value).strong());
                        if !notes.is_empty() {
                            ui.label(RichText::new(notes).color(Color32::GRAY));
                        }
                    });
                    ui.end_row();
                };
                // The boss-HP share is the fight's own yardstick; the share of the
                // team's damage only restated it, so it is not shown.
                row(ui, "Rank", format!("{} of {}", rank, total));
                row_notes(
                    ui,
                    "Damage",
                    local.damage.max(0).to_string(),
                    format!(
                        "({} of boss HP)",
                        pct(local.damage, fight.boss_max_hp as i64)
                    ),
                );
                row_notes(
                    ui,
                    "Damage per minute",
                    format!("{:.0}", dpm),
                    format!("per {denom_label}"),
                );
                // Hits come from hit packets, so they carry no provenance tag;
                // the tag describes how damage values were derived.
                row(ui, "Hits landed", local.hits.to_string());
                row(
                    ui,
                    "Shots tanked",
                    local
                        .damage_taken_hits
                        .map(|h| h.to_string())
                        .unwrap_or_else(|| "-".to_string()),
                );
                match local.damage_taken {
                    Some(d) => row_notes(
                        ui,
                        "Damage taken",
                        d.to_string(),
                        format!("({})", local.damage_taken_provenance.as_str()),
                    ),
                    None => row(ui, "Damage taken", "-".to_string()),
                }
                row(
                    ui,
                    "Damage blocked",
                    local
                        .damage_blocked
                        .map(|b| b.to_string())
                        .unwrap_or_else(|| "-".to_string()),
                );
            });
        ui.add_space(2.0);
        section_divider(ui, divider_w);
    }

    /// Section A: the local player's stats as they stood for this fight, split by
    /// source (base, gear + enchants, exaltations, crucible).
    ///
    /// The gear is the loadout recorded for the fight itself, so a later gear
    /// swap cannot rewrite it, and so is the Blood Ritual and Crucible the fight
    /// was fought under. Maxed stats and exaltations come from the account cache,
    /// which reflects the present rather than the fight -- stated in the row note
    /// so the breakdown is not read as a historical fact.
    fn render_stats_section(
        &self,
        ui: &mut egui::Ui,
        ctx: &mut PanelContext,
        fight: &FightRecord,
        local: &ParticipantRecord,
        divider_w: f32,
    ) {
        ui.add_space(2.0);
        section_header(ui, "Stats");
        ui.add_space(4.0);

        let cache = &ctx.account_data.characters;
        let Some(character) = cache.find_any_character(fight.local_char_id) else {
            ui.label(
                RichText::new(
                    "This character is not in the account cache, so no stat breakdown \
                     could be built for this fight.",
                )
                .color(Color32::GRAY),
            );
            return;
        };
        let mut loadout = crate::panels::derived_stats::build_loadout(character, cache);
        if local.equipment.iter().any(|&slot| slot >= 0) {
            loadout.equipment = local.equipment.iter().map(|&slot| slot.max(0)).collect();
            loadout.enchants = local.equipment_enchants.to_vec();
        }
        // Blood Ritual and Crucible come from the *fight's* own record, not from
        // the character's state now: the engine cannot see either as a numeric
        // stat, so the processor pushes them from the account cache and every fight
        // is stamped with what was true while it was fought. A fight recorded
        // before that is unstamped and reads as off, like every other
        // pre-tracking field -- rather than picking up whatever is active when the
        // card happens to be opened.
        //
        // The ritual's *tier* is part of that record: a character's recorded tier is
        // cleared the moment the ritual is switched off, so resolving the tier here
        // (as this used to, from the fight's on/off window alone) dropped the Blood
        // Ritual from fights that had already been recorded, and re-adding it when
        // the ritual was switched back on.
        loadout.blood_ritual =
            fight_ritual_id(&fight.boosts).and_then(|id| cache.blood_ritual_def(id));
        // The crucible's definitions belong to the season, not to the character, so
        // the marker's state *now* must not decide whether the fight was fought
        // under them.
        loadout.crucible = if fight
            .boosts
            .iter()
            .any(|b| b.stat == "Crucible" && b.to > b.from)
        {
            cache.active_crucible.clone()
        } else {
            None
        };
        let derived = realmhound_core::stats::derived::derive(get_asset_manager(), &loadout);

        let attrs = &derived.attributes;
        // Exactly the character page's Attributes readout: the stat's potion
        // icon and name, then the value cells (Total plus the Gear / Exalts /
        // Crucible breakdown) drawn by the shared renderer, so the colors,
        // brackets and column widths match the Character Stats page. The maxed
        // flags come from the account cache, like the maxed/exalt/crucible values
        // themselves. The eight stats are paired into two columns of four exactly
        // as the character page pairs them (HP/MP, ATT/DEF, SPD/DEX, VIT/WIS), so
        // the block reads as a compact table rather than one long list.
        let maxed = character.maxed_flags();
        let rows = [
            [
                ("HP", "Max HP", &attrs.max_hp, maxed[0]),
                ("MP", "Max MP", &attrs.max_mp, maxed[1]),
            ],
            [
                ("ATT", "Attack", &attrs.attack, maxed[2]),
                ("DEF", "Defense", &attrs.defense, maxed[3]),
            ],
            [
                ("SPD", "Speed", &attrs.speed, maxed[4]),
                ("DEX", "Dexterity", &attrs.dexterity, maxed[5]),
            ],
            [
                ("VIT", "Vitality", &attrs.vitality, maxed[6]),
                ("WIS", "Wisdom", &attrs.wisdom, maxed[7]),
            ],
        ];
        let widths = crate::panels::derived_stats::attr_col_widths(ui);
        egui::Grid::new("my_performance_stats")
            .num_columns(12)
            .spacing([STATS_GRID_GAP, 4.0])
            .show(ui, |ui| {
                // One header band per stat column.
                for _ in 0..2 {
                    ui.label("");
                    crate::panels::derived_stats::attr_header_cell(
                        ui,
                        widths.total,
                        "Total",
                        crate::panels::derived_stats::MAXED_COLOR,
                    );
                    crate::panels::derived_stats::attr_header_cell(
                        ui,
                        widths.gear,
                        "Gear",
                        crate::panels::derived_stats::GEAR_DIM,
                    );
                    crate::panels::derived_stats::attr_header_cell(
                        ui,
                        widths.exalt,
                        "Exalts",
                        crate::panels::derived_stats::EXALT_DIM,
                    );
                    crate::panels::derived_stats::attr_header_cell(
                        ui,
                        widths.crucible,
                        "Crucible",
                        crate::panels::derived_stats::CRUCIBLE_DIM,
                    );
                    crate::panels::derived_stats::attr_header_cell(
                        ui,
                        widths.blood_ritual,
                        "Blood Ritual",
                        crate::panels::derived_stats::BLOOD_RITUAL_COLOR,
                    );
                }
                ui.end_row();
                for pair in rows {
                    for (abbr, label, attr, is_maxed) in pair {
                        // The stat's name lives in the icon's tooltip: the potion
                        // sprite already identifies the row, and printing the name
                        // eight times was noise next to the numbers.
                        ui.horizontal(|ui| {
                            let (rect, _) = ui
                                .allocate_exact_size(egui::Vec2::splat(16.0), egui::Sense::hover());
                            if let Some(id) = crate::panels::character_card::stat_potion_id(abbr) {
                                ctx.sprite_renderer.draw_sprite_in_rect(ui, id, rect);
                            }
                        })
                        .response
                        .hover_tip(label);
                        crate::panels::derived_stats::attr_value_cells(ui, attr, is_maxed, &widths);
                    }
                    ui.end_row();
                }
            });
        ui.add_space(2.0);
        section_divider(ui, divider_w);
    }

    /// Section B: the boosts the server reported on the local player during the
    /// fight -- consumables, ally buffs, gear procs and condition effects --
    /// condensed to one row per effect and source, with the durations summed
    /// across the whole fight.
    fn render_boost_section(&self, ui: &mut egui::Ui, ctx: &mut PanelContext, fight: &FightRecord) {
        ui.add_space(10.0);
        section_header(ui, "Boosts").hover_tip(
            "One row per effect and source; the duration is the total time it was held. \
             The source is inferred -- the wire names none.",
        );
        ui.add_space(4.0);

        // Blood Ritual and Crucible are recorded so the stats block can show the
        // state the fight was actually fought under (see `render_stats_section`);
        // as boosts they would only repeat the pill the stats table already
        // breaks down, so they stay out of this table.
        let live: Vec<_> = fight
            .boosts
            .iter()
            .filter(|b| b.stat != "Blood Ritual" && b.stat != "Crucible")
            .cloned()
            .collect();
        let rows = condensed_boosts(&live);
        if rows.is_empty() {
            ui.label(
                RichText::new(
                    "No stat or condition boost was observed on you in this fight (or the \
                     fight predates boost tracking).",
                )
                .color(Color32::GRAY),
            );
            return;
        }
        egui::Grid::new("my_performance_boosts")
            .num_columns(5)
            .spacing([18.0, 4.0])
            .show(ui, |ui| {
                ui.label("");
                for header in ["Effect", "Amount", "Duration", "Source"] {
                    ui.label(RichText::new(header).color(Color32::GRAY).small());
                }
                ui.end_row();
                for r in &rows {
                    let (rect, _) =
                        ui.allocate_exact_size(egui::Vec2::splat(16.0), egui::Sense::hover());
                    match &r.icon {
                        BoostIcon::Item(id) => {
                            ctx.sprite_renderer.draw_sprite_in_rect(ui, *id, rect);
                        }
                        BoostIcon::Condition(icon) => {
                            ctx.sprite_renderer
                                .draw_outlined_embedded_icon(ui, *icon, rect);
                        }
                        BoostIcon::None => {}
                    }
                    ui.label(&r.effect);
                    ui.label(r.amount());
                    ui.label(fmt_duration(r.duration_ms));
                    ui.label(RichText::new(&r.source).color(Color32::GRAY));
                    ui.end_row();
                }
            });
    }

    /// Section C: the loadout recorded for this fight, each item with the
    /// enchantments it had at the time.
    fn render_gear_section(
        &self,
        ui: &mut egui::Ui,
        ctx: &mut PanelContext,
        local: &ParticipantRecord,
        divider_w: f32,
    ) {
        ui.add_space(10.0);
        section_header(ui, "Gear");
        ui.add_space(4.0);
        ui.label(
            RichText::new(
                "The loadout recorded for this fight, weapon first. Hover a slot for \
                 the item and the enchantments it had at the time.",
            )
            .color(Color32::GRAY)
            .small(),
        );
        ui.add_space(4.0);
        // The same large inventory cells the Character Stats page uses, one column
        // per slot: the loadout item on top, then anything swapped into that slot
        // during the fight beneath it at the same icon size, so an alternative reads
        // as an alternative to its own slot rather than as a separate list. The item
        // and its enchantments (gems drawn on the cell) are described on hover.
        let gear: Vec<realmhound_core::vault::CharacterItem> = (0..4)
            .map(|slot| {
                if local.equipment[slot] < 0 {
                    realmhound_core::vault::CharacterItem::empty()
                } else {
                    realmhound_core::vault::CharacterItem {
                        item_id: local.equipment[slot],
                        enchant_ids: local.equipment_enchants[slot].clone(),
                        ..Default::default()
                    }
                }
            })
            .collect();
        // Only the weapon slot is recorded per hit, so a weapon swap is recoverable
        // from the damage buckets; an armour, ability or ring swap is not, and those
        // columns show the single item the fight was recorded with.
        let main_weapon = local.equipment[0];
        let swapped: Vec<&WeaponContribution> = local
            .weapons
            .iter()
            .filter(|w| w.weapon_id != main_weapon && w.damage > 0)
            .collect();
        let card = crate::panels::character_card::CharacterCardWidget::compact();
        ui.horizontal(|ui| {
            for (slot, item) in gear.iter().enumerate() {
                ui.vertical(|ui| {
                    card.render_item_slot(ui, item, ctx.sprite_renderer);
                    // An alternate keeps its own enchantments, so its tooltip
                    // describes the item as it was worn at the time.
                    if slot == 0 {
                        for w in &swapped {
                            let alt = realmhound_core::vault::CharacterItem {
                                item_id: w.weapon_id,
                                enchant_ids: w.enchants.clone(),
                                ..Default::default()
                            };
                            card.render_item_slot(ui, &alt, ctx.sprite_renderer);
                        }
                    }
                });
                ui.add_space(crate::panels::character_card::SLOT_SPACING);
            }
        });
        ui.add_space(2.0);
        section_divider(ui, divider_w);
    }

    /// Section E.1: the local player's damage split by weapon. The per-shot value
    /// is rolled from the map seed and the player's Attack at shoot time -- the
    /// server never reports your own damage -- hence the `Self-computed` tag.
    fn render_weapon_section(
        &self,
        ui: &mut egui::Ui,
        ctx: &mut PanelContext,
        local: &ParticipantRecord,
    ) {
        ui.add_space(10.0);
        section_header(ui, "Damage by weapon").hover_tip(
            "Self-computed: each hit's value is rolled from the map seed and your \
                 Attack at shoot time, then reduced by the target's Defense.",
        );
        ui.add_space(4.0);
        if local.weapons.is_empty() {
            ui.label(
                RichText::new(
                    "No weapon damage was attributed to you in this fight (or the fight \
                     predates per-weapon tracking).",
                )
                .color(Color32::GRAY),
            );
            return;
        }
        ui.add_space(4.0);
        egui::Grid::new("my_performance_weapons")
            .num_columns(4)
            .spacing([18.0, 6.0])
            .striped(true)
            .show(ui, |ui| {
                for header in ["Weapon", "Hits", "Average", "Damage"] {
                    ui.label(RichText::new(header).color(Color32::GRAY).small());
                }
                ui.end_row();
                for w in &local.weapons {
                    // The rows below this one are disjoint shares of the weapon's
                    // hits (enchant patterns and other items' weapon-shot procs),
                    // so the weapon's own row is the remainder -- that is what
                    // makes "native shots" and "shots added by the enchant"
                    // add up to the total with no overlap. When an enchant
                    // *replaces* the weapon's patterns (a SetSubAttack), the
                    // remainder is zero and only the enchant row is shown.
                    let sub_hits: u64 = w.patterns.iter().map(|p| p.hits).sum::<u64>()
                        + w.item_procs.iter().map(|p| p.hits).sum::<u64>();
                    let sub_damage: i64 = w.patterns.iter().map(|p| p.damage.max(0)).sum::<i64>()
                        + w.item_procs.iter().map(|p| p.damage.max(0)).sum::<i64>();
                    let native_hits = w.hits.saturating_sub(sub_hits);
                    // With no native hits there is no native damage either; any
                    // leftover is rounding from scaling the sub-rows.
                    let native_damage = if native_hits == 0 {
                        0
                    } else {
                        (w.damage.max(0) - sub_damage).max(0)
                    };
                    // The item's own cell, enchant gems and tooltip included, the
                    // way the character page's weapon line draws it: the gems show
                    // which enchantments were on it, and hovering anywhere on the
                    // cell opens the same tooltip the big gear icons use. Shown even
                    // when every shot came from an enchant, so the weapon always
                    // heads its group.
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 6.0;
                        let ench: Vec<i32> = w.enchants.iter().map(|&e| e as i32).collect();
                        ctx.sprite_renderer.render_item_sprite_with_enchants_native(
                            ui,
                            w.weapon_id,
                            &ench,
                            20.0,
                        );
                        ui.label(item_name(w.weapon_id));
                    });
                    ui.label(native_hits.to_string());
                    let avg = if native_hits > 0 {
                        format!("{:.1}", native_damage as f64 / native_hits as f64)
                    } else {
                        "-".to_string()
                    };
                    ui.label(avg);
                    ui.label(RichText::new(native_damage.to_string()).strong());
                    ui.end_row();

                    // Extra firing patterns this weapon used (an enchantment's
                    // sub-attack, or any other added pattern), shown beneath it
                    // with their own hits and value. A subset of the row above,
                    // never extra damage. The default pattern stays in the weapon
                    // row and is not repeated.
                    let default_pid = if w.patterns.iter().any(|p| p.projectile_id == -1) {
                        -1
                    } else {
                        w.patterns
                            .iter()
                            .max_by_key(|p| p.hits)
                            .map(|p| p.projectile_id)
                            .unwrap_or(0)
                    };
                    for p in &w.patterns {
                        if p.enchant_id.is_none() && p.projectile_id == default_pid {
                            continue;
                        }
                        ui.horizontal(|ui| {
                            ui.add_space(16.0);
                            let label = match p.enchant_id {
                                Some(enchant_id) => {
                                    let (rect, _) = ui.allocate_exact_size(
                                        egui::vec2(16.0, 16.0),
                                        egui::Sense::hover(),
                                    );
                                    ctx.sprite_renderer
                                        .draw_enchant_sprite_in_rect(ui, enchant_id, rect);
                                    let name = get_asset_manager()
                                        .enchant_name(enchant_id)
                                        .unwrap_or_else(|| format!("Enchant 0x{enchant_id:X}"));
                                    // An enchant that supplies several patterns gets
                                    // one row each (the wider 2-projectile swing and
                                    // the narrower extra shot); number them so the
                                    // rows are distinguishable.
                                    let same_enchant = w
                                        .patterns
                                        .iter()
                                        .filter(|q| q.enchant_id == Some(enchant_id))
                                        .count();
                                    if same_enchant > 1 {
                                        let pid = p.projectile_id;
                                        let which = if pid < 0 {
                                            "default".to_string()
                                        } else {
                                            pid.to_string()
                                        };
                                        format!("{name} (pattern {which})")
                                    } else {
                                        name
                                    }
                                }
                                None => {
                                    let pid = p.projectile_id;
                                    if pid < 0 {
                                        "Sub-attack".to_string()
                                    } else {
                                        format!("Sub-attack {pid}")
                                    }
                                }
                            };
                            ui.label(RichText::new(label).italics()).on_hover_text(
                                "Shots fired with this additional firing pattern, listed \
                                 separately from the weapon's own shots so the two rows never \
                                 overlap. An enchantment that replaces the weapon's pattern \
                                 takes the whole row (the weapon line is then hidden).",
                            );
                        });
                        ui.label(p.hits.to_string());
                        let avg = if p.hits > 0 {
                            format!("{:.1}", p.damage.max(0) as f64 / p.hits as f64)
                        } else {
                            "-".to_string()
                        };
                        ui.label(avg);
                        ui.label(RichText::new(p.damage.max(0).to_string()).strong());
                        ui.end_row();
                    }

                    // Lethal Strike's share of this weapon's damage (the cloak's
                    // per-hit bonus plus its two simulated side procs), shown on
                    // its own line so the cloak's contribution is visible while
                    // staying inside the weapon's total.
                    if !w.ls.is_empty() {
                        for ls in &w.ls {
                            ui.horizontal(|ui| {
                                ui.add_space(16.0);
                                if ls.item_id > 0 {
                                    ctx.sprite_renderer.render_item_sprite_with_enchants_native(
                                        ui,
                                        ls.item_id,
                                        &[],
                                        16.0,
                                    );
                                }
                                let cloak_name = if ls.item_id > 0 {
                                    ctx.sprite_renderer
                                        .item_name(ls.item_id)
                                        .unwrap_or_else(|| item_name(ls.item_id))
                                } else {
                                    String::new()
                                };
                                let label = if cloak_name.is_empty() {
                                    "Lethal Strike".to_string()
                                } else {
                                    format!("Lethal Strike - {cloak_name}")
                                };
                                ui.label(RichText::new(label).italics()).on_hover_text(
                                    "Damage this cloak's Lethal Strike added on top of these \
                                     hits: the per-hit bonus, plus the two side procs the game \
                                     fires without packets (those are simulated from the \
                                     cloak's params and your WIS). A subset of the weapon row \
                                     above.",
                                );
                            });
                            ui.label(ls.hits.to_string());
                            let avg = if ls.hits > 0 {
                                format!("{:.1}", ls.damage.max(0) as f64 / ls.hits as f64)
                            } else {
                                "-".to_string()
                            };
                            ui.label(avg);
                            ui.label(RichText::new(ls.damage.max(0).to_string()).strong());
                            ui.end_row();
                        }
                    }

                    // Weapon-shot procs from other equipped items (Holy Barrage),
                    // which fire alongside the weapon but belong to their own
                    // item. Shown with that item's icon, inside the weapon total.
                    for proc in &w.item_procs {
                        ui.horizontal(|ui| {
                            ui.add_space(16.0);
                            ctx.sprite_renderer.render_item_sprite_with_enchants_native(
                                ui,
                                proc.item_id,
                                &[],
                                16.0,
                            );
                            let name = ctx
                                .sprite_renderer
                                .item_name(proc.item_id)
                                .unwrap_or_else(|| item_name(proc.item_id));
                            ui.label(RichText::new(name).italics()).on_hover_text(
                                "Shots this item's weapon-shot proc fired alongside the weapon \
                                 (for example Holy Barrage), listed separately from the \
                                 weapon's own shots so the two rows never overlap.",
                            );
                        });
                        ui.label(proc.hits.to_string());
                        let avg = if proc.hits > 0 {
                            format!("{:.1}", proc.damage.max(0) as f64 / proc.hits as f64)
                        } else {
                            "-".to_string()
                        };
                        ui.label(avg);
                        ui.label(RichText::new(proc.damage.max(0).to_string()).strong());
                        ui.end_row();
                    }
                }
            });
    }

    /// Section E.2: the local player's ability activations, each credited the
    /// damage the game reported for it -- the volley the server fired for that
    /// item, or the server-applied effect it declared (a nova, poison, hex).
    ///
    /// An activation whose damage never reached the client stays listed with no
    /// damage instead of being dropped -- nothing is silently omitted.
    fn render_ability_section(
        &self,
        ui: &mut egui::Ui,
        ctx: &mut PanelContext,
        fight: &FightRecord,
    ) {
        ui.add_space(10.0);
        section_header(ui, "Damage by ability").hover_tip(
            "Damage the game reported for this ability. The server sends the damage \
             of the volleys it fires for you (a spell's bolts) and of the effects it \
             applies for you (a mushroom's nova, thrown poison); each figure is \
             credited to the activation it belongs to. An ability whose damage never \
             reached the client stays blank.",
        );
        ui.add_space(4.0);
        if fight.abilities.is_empty() {
            ui.label(
                RichText::new(
                    "No ability activations were observed in this fight (or the fight \
                     predates ability tracking).",
                )
                .color(Color32::GRAY),
            );
            return;
        }
        ui.add_space(4.0);

        // One row per ability (item + enchants), with its activations and whatever
        // packet-borne damage could be credited across them.
        struct FormRow {
            skin: i32,
            activations: usize,
            damage: i64,
            hits: u64,
        }
        struct Row {
            item_id: i32,
            enchants: Vec<u16>,
            activations: usize,
            damage: i64,
            hits: u64,
            /// Damage fired in a sigil's animal form, shown as an indented
            /// sub-row under the item's total.
            form: Option<FormRow>,
        }
        let mut rows: Vec<Row> = Vec::new();
        for a in &fight.abilities {
            let row = match rows
                .iter_mut()
                .find(|r| r.item_id == a.item_id && r.enchants == a.enchants)
            {
                Some(r) => r,
                None => {
                    rows.push(Row {
                        item_id: a.item_id,
                        enchants: a.enchants.clone(),
                        activations: 0,
                        damage: 0,
                        hits: 0,
                        form: None,
                    });
                    rows.last_mut().expect("just pushed")
                }
            };
            row.activations += 1;
            row.damage += a.damage;
            row.hits += a.hits;
            if let Some(skin) = a.form_skin {
                let form = row.form.get_or_insert(FormRow {
                    skin,
                    activations: 0,
                    damage: 0,
                    hits: 0,
                });
                form.skin = skin;
                form.activations += 1;
                form.damage += a.damage;
                form.hits += a.hits;
            }
        }
        rows.sort_by(|a, b| {
            b.damage
                .cmp(&a.damage)
                .then(b.activations.cmp(&a.activations))
        });

        egui::Grid::new("my_performance_abilities")
            .num_columns(4)
            .spacing([18.0, 6.0])
            .striped(true)
            .show(ui, |ui| {
                for header in ["Ability", "Activations", "From packets", "Notes"] {
                    ui.label(RichText::new(header).color(Color32::GRAY).small());
                }
                ui.end_row();
                for r in &rows {
                    // Same item cell as the weapon table: enchant gems, glow and
                    // the shared item tooltip.
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 6.0;
                        let ench: Vec<i32> = r.enchants.iter().map(|&e| e as i32).collect();
                        ctx.sprite_renderer
                            .render_item_sprite_with_enchants_native(ui, r.item_id, &ench, 20.0);
                        ui.label(item_name(r.item_id));
                    });
                    ui.label(r.activations.to_string());
                    if r.damage > 0 {
                        ui.label(RichText::new(r.damage.to_string()).strong());
                        ui.label(RichText::new(format!("{} packet hit(s)", r.hits)).small());
                    } else {
                        ui.label(RichText::new("-").color(Color32::GRAY));
                        // Say which blank this is: an ability whose declared
                        // effect never connected (its damage is applied by the
                        // server, so nothing means the nova/poison missed) versus
                        // one whose shots the server reported no hit for.
                        let server_applied = get_asset_manager()
                            .server_applied_damage_window_ms(r.item_id)
                            .is_some();
                        let note = if server_applied {
                            "the server-applied effect never connected"
                        } else {
                            "the server reported no hits from this ability's shots"
                        };
                        ui.label(RichText::new(note).color(Color32::GRAY).small());
                    }
                    ui.end_row();

                    // Sub-row: the part of the item's damage fired in its
                    // animal form, with the form's own sprite.
                    if let Some(form) = &r.form {
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 6.0;
                            ui.add_space(26.0);
                            let (rect, _) = ui
                                .allocate_exact_size(egui::vec2(20.0, 20.0), egui::Sense::hover());
                            ctx.sprite_renderer
                                .draw_outlined_sprite_in_rect_native(ui, form.skin, rect);
                            let name = get_asset_manager()
                                .object_name(form.skin)
                                .unwrap_or_else(|| "Animal form".to_string());
                            ui.label(RichText::new(name).small());
                        });
                        ui.label(RichText::new(form.activations.to_string()).small());
                        if form.damage > 0 {
                            ui.label(RichText::new(form.damage.to_string()).strong());
                            ui.label(RichText::new(format!("{} packet hit(s)", form.hits)).small());
                        } else {
                            ui.label(RichText::new("-").color(Color32::GRAY));
                            ui.label(
                                RichText::new("no packet-borne form damage")
                                    .color(Color32::GRAY)
                                    .small(),
                            );
                        }
                        ui.end_row();
                    }
                }
            });
    }

    /// Fold an encounter run's phases into a single record for the "My
    /// Performance" view: the aggregated roster plus run-level totals, so the
    /// same renderer works for a grouped card and for a single fight.
    fn aggregated_performance_fight(&self, enc: &EncounterRecord) -> Option<FightRecord> {
        let anchor = enc
            .phases
            .iter()
            .find(|p| p.boss_object_type == enc.anchor_object_type)
            .or_else(|| enc.phases.first())?;
        let boss_max_hp = enc
            .phases
            .iter()
            .map(|p| p.boss_max_hp as i64)
            .sum::<i64>()
            .min(i32::MAX as i64) as i32;
        Some(FightRecord {
            id: 0,
            started_at: enc.started_at,
            ended_at: enc.ended_at,
            dungeon: enc.dungeon.clone(),
            dungeon_entered_at: anchor.dungeon_entered_at,
            dungeon_modifiers: anchor.dungeon_modifiers.clone(),
            map_seed: anchor.map_seed,
            boss_object_type: enc.anchor_object_type,
            boss_name: enc.display_name.clone(),
            boss_max_hp,
            boss_start_hp: boss_max_hp,
            local_object_id: anchor.local_object_id,
            local_char_id: anchor.local_char_id,
            killed: enc.killed,
            local_close_calls: enc.phases.iter().map(|p| p.local_close_calls).sum(),
            aux_member_count: None,
            spirits: enc.phases.iter().map(|p| p.spirits).sum(),
            leisurely: enc.leisurely,
            petless: enc.petless,
            spectral_hm: enc.spectral_hm,
            shatters_hm: enc.shatters_hm,
            boss_uptime_ms: enc.phases.iter().map(|p| p.boss_uptime_ms).sum(),
            boosts: merge_run_boosts(enc),
            abilities: merge_run_abilities(enc),
            participants: enc.roster.clone(),
        })
    }

    /// The fight card's sub-tab row ("Team Overview" / "My Performance"), drawn as
    /// a centered band between two dividers at the top of the card -- the same shape
    /// the Vault's Seasonal / Regular row uses -- above the header (boss bar + fight
    /// details), which stays visible in both sub-tabs. The people emote stands for
    /// the roster, the local player's own character sprite for their breakdown.
    fn render_performance_subtabs(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &mut PanelContext,
        local: Option<&ParticipantRecord>,
    ) {
        let shadcn = ctx.shadcn;
        // The band's own dividers are the row's only top and bottom edges: the
        // frame's margins alone, as the Vault's sub-tab band has, so the buttons
        // sit tight between them instead of floating in a padded strip.
        shadcn.header_band(ui, shadcn.secondary_header_fill(), |ui| {
            ui.vertical_centered(|ui| {
                ui.horizontal(|ui| {
                    if ctx
                        .sprite_renderer
                        .render_icon_button(
                            ui,
                            Some(crate::tab_icons::get_team_overview_subtab_icon()),
                            "Team Overview",
                            !self.show_performance,
                            Some(Color32::WHITE),
                            None,
                        )
                        .clicked()
                    {
                        self.show_performance = false;
                    }

                    let avatar = local.and_then(|p| {
                        crate::tab_icons::get_character_avatar_icon(
                            p.object_type,
                            p.skin_id,
                            p.tex1,
                            p.tex2,
                        )
                    });
                    if ctx
                        .sprite_renderer
                        .render_icon_button(
                            ui,
                            avatar,
                            "My Performance",
                            self.show_performance,
                            Some(Color32::WHITE),
                            None,
                        )
                        .clicked()
                    {
                        self.show_performance = true;
                    }
                });
            });
        });
        ui.add_space(4.0);
    }

    /// One boss of a grouped run, in the "My Performance" view: the boss's own
    /// header -- exactly the row the Team Overview lists, with the status, the
    /// duration and the Main badge inline after its HP -- over a foldable block of
    /// that boss's breakdown. Damage is read per boss because a phase is what the
    /// player actually fought, and it is what the roster rows above report.
    ///
    /// The fold state is the Team Overview's own, so the boss unfolded there is
    /// the one unfolded here and every other row stays collapsed.
    fn render_boss_performance(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &mut PanelContext,
        enc: &EncounterRecord,
        phase: &FightRecord,
        anchor_id: Option<i64>,
        run_id: &str,
        clip_mode: bool,
        clip_content_width: &mut Option<f32>,
    ) {
        let phase_name = match phase.aux_member_count {
            Some(count) if count > 0 => format!("{} x{count}", phase.boss_name),
            _ => phase.boss_name.clone(),
        };
        let (phase_stats, phase_spirits) = boss_row_stats_parts(
            phase.boss_object_type,
            phase.boss_start_hp,
            phase.boss_max_hp,
            phase.total_damage(),
            phase.spirits,
        );
        let (state, scolor) = if phase.killed || enc.killed {
            ("Completed", Color32::from_rgb(120, 200, 120))
        } else {
            ("Escaped", Color32::GRAY)
        };
        let expanded = clip_mode || self.expanded_phases.contains(&phase.id);
        let arrow = if expanded { "▼" } else { "▶" };
        let header = format!("{arrow}  {phase_name}   {phase_stats}");
        ui.horizontal(|ui| {
            if !clip_mode {
                crate::image_clip::clip_button_labeled(
                    ui,
                    crate::image_clip::ClipTarget::CombatEncounterPhase {
                        run_id: run_id.to_string(),
                        phase_id: phase.id,
                    },
                    ctx.image_clip,
                );
            }
            if phase.boss_object_type != 0 {
                let (rect, _) =
                    ui.allocate_exact_size(egui::vec2(22.0, 22.0), egui::Sense::hover());
                draw_boss_sprite(
                    ctx.sprite_renderer,
                    ui,
                    phase.boss_object_type,
                    phase.shatters_hm,
                    rect,
                );
            }
            if ui
                .add(egui::Button::new(RichText::new(header).strong()).frame(false))
                .clicked()
            {
                if expanded {
                    self.expanded_phases.remove(&phase.id);
                } else {
                    self.expanded_phases.insert(phase.id);
                }
            }
            if let Some(spirits) = phase_spirits {
                let (rect, _) =
                    ui.allocate_exact_size(egui::vec2(16.0, 16.0), egui::Sense::hover());
                draw_spirit_sprite(
                    ctx.sprite_renderer,
                    ui,
                    phase.boss_object_type == MV_UMI_TYPE,
                    rect,
                );
                ui.label(format!("Spirits {spirits}"));
            }
            ui.label(fmt_duration(phase.duration_ms()));
            ui.label(RichText::new(state).color(scolor).small());
            // Kitsune Umi is an optional boss: a card she is the only boss of still
            // headlines on her, but she is never the run's "Main".
            if Some(phase.id) == anchor_id
                && !get_asset_manager().is_treasure_crate(phase.boss_object_type)
                && phase.boss_object_type != MV_UMI_TYPE
            {
                ui.label(
                    RichText::new("Main")
                        .color(Color32::from_rgb(0xff, 0xc1, 0x00))
                        .small()
                        .strong(),
                )
                .hover_tip("Main dungeon boss (shown in the HP bar above).");
            }
        });
        if expanded {
            // The expanded section reads as its own little card inside the run,
            // exactly like the character page's stat cards: a rounded outline
            // instead of an indent line, hugging the data it holds -- the Stats
            // table's width -- rather than stretching the whole card, with the
            // section dividers running that full width.
            ui.add_space(2.0);
            let width = section_divider_width(ui);
            clear_divider_rows(ui);
            let card = section_frame(ui).show(ui, |ui| {
                ui.set_min_width(width);
                self.render_my_performance(ui, ctx, phase, width);
            });
            paint_divider_rows(ui, card.response.rect.shrink(CARD_PADDING));
            *clip_content_width = Some(card.response.rect.width());
        }
        ui.add_space(6.0);
    }

    /// "My Performance": the local player's own breakdown for one fight -- where
    /// they placed, what they dealt and took, and how their damage was built.
    /// Every figure here is Combat History's own reconstruction for the local
    /// player, which is why the section is labelled by provenance.
    fn render_my_performance(
        &self,
        ui: &mut egui::Ui,
        ctx: &mut PanelContext,
        fight: &FightRecord,
        divider_w: f32,
    ) {
        let Some(local) = fight.participants.iter().find(|p| p.is_local) else {
            ui.label(
                RichText::new("No local-player row was recorded for this fight.")
                    .color(Color32::GRAY),
            );
            return;
        };
        // The fight's own loadout, derived once for the pet row: the pet's name,
        // skin and abilities come from the account cache exactly as the ATTRIBUTES
        // panel shows them, since the wire carries only the pet's type id.
        let derived: Option<realmhound_core::stats::derived::DerivedStats> = {
            let cache = &ctx.account_data.characters;
            cache
                .find_any_character(fight.local_char_id)
                .map(|character| {
                    let mut loadout = crate::panels::derived_stats::build_loadout(character, cache);
                    if local.equipment.iter().any(|&slot| slot >= 0) {
                        loadout.equipment =
                            local.equipment.iter().map(|&slot| slot.max(0)).collect();
                        loadout.enchants = local.equipment_enchants.to_vec();
                    }
                    realmhound_core::stats::derived::derive(
                        realmhound_core::assets::get_asset_manager(),
                        &loadout,
                    )
                })
        };

        let rank = fight
            .participants
            .iter()
            .position(|p| p.is_local)
            .map(|i| i + 1)
            .unwrap_or(1);
        let total = fight.participants.len();
        // Boss uptime is only known for fights recorded after it was tracked; on
        // older rows the whole fight duration is the denominator and the row says
        // so rather than pretending the fight was continuous.
        let (denom_ms, denom_label) = if fight.boss_uptime_ms > 0 {
            (fight.boss_uptime_ms, "boss uptime")
        } else {
            (fight.duration_ms(), "whole fight duration")
        };
        let dpm = if denom_ms > 0 {
            local.damage.max(0) as f64 * 60_000.0 / denom_ms as f64
        } else {
            0.0
        };

        // Sections run in the order the feature was specified, with the summary
        // lifted to the top: it describes the whole fight rather than any one
        // section, so it reads directly under the boss header -- then the stats the
        // fight was fought with, the boosts observed on the player, the gear worn,
        // and finally how the damage was built.
        self.render_summary_section(ui, fight, local, rank, total, dpm, denom_label, divider_w);
        self.render_stats_section(ui, ctx, fight, local, divider_w);
        self.render_gear_section(ui, ctx, local, divider_w);

        self.render_weapon_section(ui, ctx, local);
        self.render_ability_section(ui, ctx, fight);

        ui.add_space(10.0);
        section_header(ui, "Pets, Summons and other sources").hover_tip(
            "Pet and summon hits are credited to you by the game, and so is damage from a \
             dungeon mechanic that strikes the boss for you -- a Parasite Chambers barrel \
             pushed into it, a Galleon cannonball. They are listed here so the split is \
             visible, and they are excluded from your weapon and ability damage.",
        );
        ui.add_space(4.0);
        if local.summons.is_empty() {
            ui.label(
                RichText::new("No pet, summon or other source hits were recorded in this fight.")
                    .color(Color32::GRAY),
            );
        } else {
            egui::Grid::new("my_performance_pets")
                .num_columns(4)
                .spacing([18.0, 4.0])
                .show(ui, |ui| {
                    ui.label(RichText::new("Entity").color(Color32::GRAY).small());
                    ui.label(RichText::new("Hits").color(Color32::GRAY).small());
                    ui.label(RichText::new("Damage").color(Color32::GRAY).small());
                    ui.label(RichText::new("Average").color(Color32::GRAY).small());
                    ui.end_row();
                    for s in &group_summons(&local.summons) {
                        // Name and draw the entity from its own object type when it
                        // has one: a summoned creature's type is its identity, so
                        // "Summon Pocket Rat" is `0x4683` with that object's sprite.
                        // Pets keep the skin (`pet_type`) and their own sprite path,
                        // and rows recorded before the type was stored fall back to
                        // the old generic label.
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 6.0;
                            if s.is_pet {
                                // The row carries the pet's skin, snapshotted at fight
                                // time from the account cache -- the same value the
                                // ATTRIBUTES panel draws and names. The wire's pet type id
                                // is not a sprite, which is why this row used to show a
                                // placeholder ("Pet" over a potion icon).
                                let manager = realmhound_core::assets::get_asset_manager();
                                let skin = s.pet_type;
                                let (rect, _) = ui.allocate_exact_size(
                                    egui::Vec2::splat(16.0),
                                    egui::Sense::hover(),
                                );
                                if skin != 0
                                    && !ctx
                                        .sprite_renderer
                                        .draw_outlined_sprite_in_rect(ui, skin, rect)
                                {
                                    ctx.sprite_renderer.draw_sprite_in_rect(ui, skin, rect);
                                }
                                let name = manager
                                    .object_name(skin)
                                    .filter(|n| !n.is_empty())
                                    .unwrap_or_else(|| "Pet".to_string());
                                // The abilities on hover come from the cache now, so they
                                // are offered only while it still holds this same pet.
                                let known = derived
                                    .as_ref()
                                    .filter(|d| d.pet_skin == Some(skin) && !d.pet.is_empty());
                                if let Some(d) = known {
                                    ui.label(name).on_hover_ui(|ui| {
                                        crate::panels::derived_stats::pet_abilities_tooltip(
                                            ui, &d.pet,
                                        );
                                    });
                                } else {
                                    ui.label(name);
                                }
                            } else if s.object_type != 0 {
                                let (rect, _) = ui.allocate_exact_size(
                                    egui::Vec2::splat(16.0),
                                    egui::Sense::hover(),
                                );
                                ctx.sprite_renderer
                                    .draw_sprite_in_rect(ui, s.object_type, rect);
                                let manager = realmhound_core::assets::get_asset_manager();
                                let raw = manager
                                    .object_name(s.object_type)
                                    .unwrap_or_else(|| format!("0x{:X}", s.object_type));
                                // A spirit's object entry carries no display name --
                                // `MV Kimono Summon` is an internal id -- so the name
                                // the game shows comes from the spawning item's own
                                // text ("Summon a Friendly Spirit which..."). Only
                                // substitute it where the object's own name is that
                                // kind of internal label, so a creature already named
                                // well ("Summon Bear") keeps its name.
                                let internal = raw.starts_with("MV ") || raw.contains("Summon");
                                let name = if internal {
                                    manager.summon_name(s.object_type).unwrap_or(raw)
                                } else {
                                    raw
                                };
                                // Where the creature came from. The fight resolves
                                // the item that actually created it from the
                                // player's own loadout and activations, so the row
                                // names one source and draws that item's sprite --
                                // the catalog alone lists every item that *can*
                                // spawn the creature, which reads as "from 2 items"
                                // the moment an item has an `(SB)` or shiny twin.
                                let (sources, tooltip) =
                                    summon_source_labels(&manager.summon_sources(s.object_type));
                                let mut response = ui.label(name);
                                if s.source_item != 0 {
                                    let enemy: Vec<i32> =
                                        s.source_enchants.iter().map(|&e| e as i32).collect();
                                    ui.spacing_mut().item_spacing.x = 2.0;
                                    ctx.sprite_renderer.render_item_sprite_with_enchants_native(
                                        ui,
                                        s.source_item,
                                        &enemy,
                                        16.0,
                                    );
                                    let item = manager
                                        .object_name(s.source_item)
                                        .unwrap_or_else(|| format!("0x{:X}", s.source_item));
                                    let label = ui.label(
                                        RichText::new(format!("(from {item})"))
                                            .color(Color32::GRAY)
                                            .small(),
                                    );
                                    response = response.union(label);
                                } else if sources.len() == 1 {
                                    ui.label(
                                        RichText::new(format!("(from {})", sources[0]))
                                            .color(Color32::GRAY)
                                            .small(),
                                    );
                                } else if sources.len() > 1 {
                                    ui.label(
                                        RichText::new(format!("(from {} items)", sources.len()))
                                            .color(Color32::GRAY)
                                            .small(),
                                    );
                                }
                                if !tooltip.is_empty() {
                                    response = response.on_hover_text(tooltip);
                                }
                                let _ = response;
                            } else {
                                ui.label("Summon");
                            }
                        });
                        ui.label(s.hits.to_string());
                        ui.label(s.damage.max(0).to_string());
                        ui.label(if s.hits > 0 {
                            (s.damage.max(0) / s.hits as i64).to_string()
                        } else {
                            "-".to_string()
                        });
                        ui.end_row();
                    }
                    ui.label(RichText::new("Included in your total").italics());
                    ui.label(local.summon_hits.to_string());
                    ui.label(local.summon_damage.max(0).to_string());
                    ui.label("-");
                    ui.end_row();
                });
        }
        // The boost log closes the card: it is the longest section and the most
        // detailed, so everything a reader checks first -- where they placed, the
        // stats, the gear, the damage breakdown -- sits above it, divided off.
        ui.add_space(10.0);
        section_divider(ui, divider_w);
        ui.add_space(2.0);
        self.render_boost_section(ui, ctx, fight);
    }

    /// Render the loot dropped by one boss as compact rows (bag sprite + item
    /// tiles only), placed right after that boss's damage table. When
    /// `filter_type` is `Some`, only drops from that mob type are shown so each
    /// encounter phase surfaces just its own bags; `None` shows every drop
    /// linked to the selection (used for single-boss fights). `label_x` is the
    /// screen-x of the table's "Total" column so the "Loot:" label lines up
    /// directly beneath it.
    fn render_boss_loot(
        &self,
        ui: &mut egui::Ui,
        ctx: &mut PanelContext,
        selection: &FightSelection,
        filter_type: Option<i32>,
        label_x: f32,
    ) {
        let Some(drops) = self.loot_links.get(selection) else {
            return;
        };
        let matching: Vec<&LootDropRecord> = drops
            .iter()
            .filter(|d| {
                filter_type.map_or(true, |t| {
                    d.mob_type == t
                        || realmhound_core::assets::loot_emitter_for_boss(t) == Some(d.mob_type)
                        || realmhound_core::assets::same_boss_for_loot(d.mob_type, t)
                })
            })
            .collect();
        if matching.is_empty() {
            return;
        }
        // Merge same-tier bags from this boss: two identical bags are just an
        // 8-slot overflow of one drop, so show a single bag sprite with all its
        // items. Distinct bag tiers stay as separate bags.
        let mut bags: Vec<(i32, Vec<&LootItemRecord>)> = Vec::new();
        for drop in &matching {
            match bags
                .iter_mut()
                .find(|(bag_type, _)| *bag_type == drop.bag_type)
            {
                Some((_, items)) => items.extend(drop.items.iter()),
                None => bags.push((drop.bag_type, drop.items.iter().collect())),
            }
        }

        // Moonlight Village's Challenge Gate drops two independent bags of
        // different tier at dungeon end (both attributed to the last boss).
        // Show each on its own "Loot:" row rather than side by side, since they
        // are separate drops, not one multi-bag drop.
        let one_row_per_bag = matching
            .iter()
            .any(|d| d.dungeon == realmhound_core::loot::MOONLIGHT_VILLAGE_NAME);

        ui.add_space(2.0);
        if one_row_per_bag {
            for bag in &bags {
                self.render_loot_row(ui, ctx, label_x, std::slice::from_ref(bag));
            }
        } else {
            self.render_loot_row(ui, ctx, label_x, &bags);
        }
        ui.add_space(2.0);
    }

    /// Render one "Loot:" row: the label aligned under the table's Total column
    /// followed by each bag's sprite and item tiles.
    fn render_loot_row(
        &self,
        ui: &mut egui::Ui,
        ctx: &mut PanelContext,
        label_x: f32,
        bags: &[(i32, Vec<&LootItemRecord>)],
    ) {
        ui.horizontal(|ui| {
            let cur = ui.cursor().left();
            if label_x > cur {
                ui.add_space(label_x - cur);
            }
            // "Loot:" in the same font/size as the table's "Total" row.
            ui.label(RichText::new("Loot:").strong());
            ui.add_space(4.0);
            for (i, (bag_type, items)) in bags.iter().enumerate() {
                if i > 0 {
                    ui.add_space(10.0);
                }
                crate::panels::loot::LootPanel::render_compact_bag(
                    ui,
                    *bag_type,
                    items,
                    ctx.sprite_renderer,
                );
            }
        });
    }

    /// Draw the stylized boss HP bar: the location portal on the
    /// left, a fixed-width rounded dark bar filled to the boss's discovered-HP
    /// fraction (green/orange/red by threshold), the HP numbers overlaid, and a
    /// yellow diamond + boss portrait overlapping the bar's right end. Returns
    /// the x offset (from the left edge) where the bar starts, so the meta text
    /// below can be aligned with it.
    ///
    /// Moonlight Village mechanics bosses have no finite HP pool (they floor
    /// invulnerable and are cleared by the encounter's own mechanic), so their
    /// bar is drawn full green and labelled `<party damage> / ∞` instead of a
    /// start/max HP fraction. `damage` is the total damage dealt by every
    /// participant, used only for that label.
    fn draw_boss_hp_bar(
        &self,
        ui: &mut egui::Ui,
        sprite_renderer: &mut crate::rendering::SpriteRenderer,
        portal_id: i32,
        boss_type: i32,
        start_hp: i64,
        max_hp: i64,
        damage: i64,
        shatters_hm: bool,
    ) -> f32 {
        const YELLOW: Color32 = Color32::from_rgb(0xff, 0xc1, 0x00);
        const DARK_YELLOW: Color32 = Color32::from_rgb(0xab, 0x83, 0x00);
        const DARK_BG: Color32 = Color32::from_rgb(0x0b, 0x0a, 0x10);

        const LEFT_PAD: f32 = 1.0;
        const PORTAL: f32 = 40.0;
        const GAP: f32 = 10.0;
        const BAR_WIDTH: f32 = 360.0;
        const BAR_HEIGHT: f32 = 34.0;
        const DIAMOND: f32 = 46.0;
        const PORTRAIT: f32 = 34.0;
        const ROUNDING: f32 = 6.0;

        // The diamond overhangs the bar's right end, so reserve half of it.
        let bar_inset = PORTAL + GAP;
        let total_w = LEFT_PAD + bar_inset + BAR_WIDTH + DIAMOND * 0.5;
        let row_h = DIAMOND;
        let (rect, _) = ui.allocate_exact_size(egui::vec2(total_w, row_h), egui::Sense::hover());
        let painter = ui.painter().clone();
        let content_left = rect.left() + LEFT_PAD;

        // Location portal on the far left, vertically centered. The baked 1px
        // outline extends 1px past the 40x40 sprite rect, so keep it inside the
        // allocated rect; clip captures crop at the scroll viewport's left edge.
        if portal_id != 0 {
            let p_rect = egui::Rect::from_center_size(
                egui::pos2(content_left + PORTAL * 0.5, rect.center().y),
                egui::vec2(PORTAL, PORTAL),
            );
            sprite_renderer.draw_outlined_sprite_in_rect(ui, portal_id, p_rect);
        }

        // Fixed-width bar, vertically centered in the row.
        let bar_left = content_left + bar_inset;
        let bar_rect = egui::Rect::from_min_size(
            egui::pos2(bar_left, rect.center().y - BAR_HEIGHT * 0.5),
            egui::vec2(BAR_WIDTH, BAR_HEIGHT),
        );

        // Dark background for the whole bar.
        painter.rect_filled(bar_rect, ROUNDING, DARK_BG);

        // Colored fill proportional to discovered/max HP. An uncapped boss has no
        // finite pool, so its bar is drawn full as an "infinite" bar.
        let uncapped = is_mv_boss(boss_type);
        let frac = if uncapped {
            1.0
        } else if max_hp > 0 {
            (start_hp as f32 / max_hp as f32).clamp(0.0, 1.0)
        } else {
            0.0
        };
        if let Some(fill_color) = boss_hp_fill_color(frac) {
            let fill_rect = egui::Rect::from_min_max(
                bar_rect.min,
                egui::pos2(bar_rect.left() + bar_rect.width() * frac, bar_rect.bottom()),
            );
            painter.rect_filled(fill_rect, ROUNDING, fill_color);
        }

        // Yellow outline around the bar.
        painter.rect_stroke(
            bar_rect,
            ROUNDING,
            egui::Stroke::new(3.0_f32, YELLOW),
            egui::StrokeKind::Inside,
        );

        // HP numbers, centered in the bar area left of the diamond: yellow text
        // with a 1px black outline. An uncapped boss reads "<damage> / ∞": the
        // party's total damage against an unlimited pool.
        if let Some(text) = boss_bar_label(boss_type, start_hp, max_hp, damage) {
            let font = egui::FontId::proportional(15.0);
            let text_cx = (bar_rect.left() + (bar_rect.right() - DIAMOND * 0.5)) * 0.5;
            let center = egui::pos2(text_cx, bar_rect.center().y);
            for (dx, dy) in [(-1.0, 0.0), (1.0, 0.0), (0.0, -1.0), (0.0, 1.0)] {
                painter.text(
                    center + egui::vec2(dx, dy),
                    egui::Align2::CENTER_CENTER,
                    &text,
                    font.clone(),
                    Color32::BLACK,
                );
            }
            painter.text(center, egui::Align2::CENTER_CENTER, &text, font, YELLOW);
        }

        // Yellow diamond + boss portrait overlapping the bar's right end, drawn
        // last so they sit on top of the bar.
        let dc = egui::pos2(bar_rect.right(), bar_rect.center().y);
        let h = DIAMOND * 0.5;
        let diamond = vec![
            dc + egui::vec2(0.0, -h),
            dc + egui::vec2(h, 0.0),
            dc + egui::vec2(0.0, h),
            dc + egui::vec2(-h, 0.0),
        ];
        painter.add(egui::Shape::convex_polygon(
            diamond,
            DARK_YELLOW,
            egui::Stroke::new(3.0_f32, YELLOW),
        ));
        if boss_type != 0 {
            let p_rect = egui::Rect::from_center_size(dc, egui::vec2(PORTRAIT, PORTRAIT));
            draw_boss_sprite(sprite_renderer, ui, boss_type, shatters_hm, p_rect);
        }

        // Tooltip scoped to the bar itself.
        let bar_resp = ui.interact(
            bar_rect,
            ui.id().with("boss_hp_bar_tooltip"),
            egui::Sense::hover(),
        );
        bar_resp.hover_tip(if uncapped {
            "This boss never loses HP -- it is cleared by the encounter's own \
             mechanic -- so its HP is effectively infinite. The number shown is \
             the total damage dealt by the party."
        } else {
            "Boss's HP when the fight was registered / the max HP adopted for the \
             fight. The max follows pre-damage rescaling (e.g. player-count \
             scaling); once real damage lands the pool is frozen."
        });

        LEFT_PAD + bar_inset
    }

    /// Render the participant DPS table for a set of rows.
    /// `salt` disambiguates the egui Grid id when several tables share a view.
    fn render_participant_table(
        &self,
        ui: &mut egui::Ui,
        ctx: &mut PanelContext,
        participants: &[ParticipantRecord],
        salt: &str,
        local_escaped: bool,
        show_guarded: bool,
        player_click: &mut Option<(String, i32, u32, u32)>,
    ) -> (f32, f32) {
        let attributed: i64 = participants.iter().map(|p| p.damage).sum();
        // Shares are taken against the damage we tracked, never against boss HP.
        // Boss HP is not a reliable damage denominator: it rescales with the
        // player count and it can be healed, reset, or gated by the encounter.
        // Reconciling to it would invent "damage" nobody dealt -- for example,
        // HP the game removes when players leave and the boss downscales.
        let total_hits: i64 = participants.iter().map(|p| p.hits).sum();
        let total_taken: Option<i64> = {
            let vals: Vec<i64> = participants.iter().filter_map(|p| p.damage_taken).collect();
            if vals.is_empty() {
                None
            } else {
                Some(vals.iter().sum())
            }
        };
        let total_guarded: Option<i64> = if show_guarded {
            let vals: Vec<i64> = participants
                .iter()
                .filter_map(|p| p.guarded_damage)
                .collect();
            if vals.is_empty() {
                None
            } else {
                Some(vals.iter().sum())
            }
        } else {
            None
        };
        let total_taken_hits: Option<i64> = if self.show_hits_taken {
            let vals: Vec<i64> = participants
                .iter()
                .filter_map(|p| p.damage_taken_hits)
                .map(|h| h as i64)
                .collect();
            if vals.is_empty() {
                None
            } else {
                Some(vals.iter().sum())
            }
        } else {
            None
        };
        let total_blocked: Option<i64> = if self.show_damage_blocked {
            let vals: Vec<i64> = participants
                .iter()
                .filter_map(|p| p.damage_blocked)
                .collect();
            if vals.is_empty() {
                None
            } else {
                Some(vals.iter().sum())
            }
        } else {
            None
        };
        // Denominator for the "%" column: the tracked total, always.
        let pct_base = attributed;
        let denom = pct_base.max(1);
        let show_guarded_pct = show_guarded && self.show_guarded_pct;

        let mut col1_x: f32 = ui.min_rect().left();
        let table_left = ui.available_rect_before_wrap().left();
        let mut measured_right = table_left;
        egui::Grid::new(salt)
            .num_columns(
                8 + show_guarded as usize
                    + show_guarded_pct as usize
                    + self.show_damage_blocked as usize
                    + self.show_hits_taken as usize,
            )
            .striped(true)
            .spacing(egui::vec2(6.0, 6.0))
            .show(ui, |ui| {
                ui.label(RichText::new("#").strong());
                col1_x = ui.label(RichText::new("Teammates").strong()).rect.left();
                if self.show_dmg {
                    ui.label(RichText::new("Raw DMG").strong());
                    ui.label(RichText::new("% of tracked dmg").strong())
                        .hover_tip(
                            "Share of damage tracked by RealmHound, not absolute \
                             raid DPS (visibility gaps exist). Boss HP is not used \
                             as the denominator because it rescales with the \
                             player count and can be healed, reset, or gated by \
                             the fight.",
                        );
                }
                if self.show_hits {
                    ui.label(RichText::new("Hits landed").strong()).hover_tip(
                        "Number of damaging hits this player landed on the \
                             boss/enemies (offensive hits dealt, not damage taken).",
                    );
                }
                if self.show_damage_taken {
                    ui.label(RichText::new("Damage taken").strong()).hover_tip(
                        "Damage this player took from the boss/enemies during \
                             the fight. Exact for other visible players; estimated \
                             for you (the game never sends your own damage taken). \
                             \"-\" means no data was captured.",
                    );
                }
                if self.show_hits_taken {
                    ui.label(RichText::new("Hits taken").strong()).hover_tip(
                        "Number of incoming hits this player took from the \
                         boss/enemies during the fight. \"-\" means the fight \
                         predates hits-taken tracking.",
                    );
                }
                if self.show_damage_blocked {
                    ui.label(RichText::new("Damage blocked").strong())
                        .hover_tip(
                            "Damage negated by your defense and other post-defense \
                             mitigation (armor Damage Resistance enchants, Armor of \
                             Nil, Knight shields, Armored, Invulnerable). Only \
                             reconstructable for you; other players show \"-\".",
                        );
                }
                if show_guarded {
                    ui.label(RichText::new("Guarded").strong()).hover_tip(
                        "Damage dealt to Oryx 3 while he was Guarded (shield \
                             raised). If excessive, it triggers his Silence \
                             counter. It is also included in \
                             Raw DMG. \"-\" means the fight predates this tracking.",
                    );
                }
                if show_guarded_pct {
                    ui.label(RichText::new("% of guarded dmg").strong())
                        .hover_tip(
                            "This player's share of the party's total guarded damage. \
                             \"-\" means the fight predates guarded-damage tracking.",
                        );
                }
                ui.label(RichText::new("Gear").strong()).hover_tip(
                    "Only shows the items that contributed the most to the \
                         player's DPS.",
                );
                let accuracy_header = ui
                    .label(RichText::new("Tracking accuracy").strong())
                    .hover_tip(
                        "How this client recorded the damage value \
                         (Observed / Self-computed), not player hit accuracy.",
                    );
                ui.end_row();

                // Right edge the striped rows extend to (the widest column, the
                // "Tracking accuracy" header). Local-player highlight bands are
                // stretched to this so they end where every other row ends
                // instead of at their own (narrower) last cell.
                let mut table_right = accuracy_header.rect.right();
                let mut local_bands: Vec<(egui::layers::ShapeIdx, egui::Rect)> = Vec::new();
                let am = get_asset_manager();
                let is_renderable_pet = |pet: &realmhound_core::combat::PetInfo| {
                    pet.pet_type > 0 && am.object_class(pet.pet_type).as_deref() != Some("Pet")
                };
                let any_renderable_pet = participants
                    .iter()
                    .any(|p| p.pet.as_ref().is_some_and(is_renderable_pet));

                for (i, p) in participants.iter().enumerate() {
                    // Reserve a background shape up front so the local-player
                    // row highlight paints beneath the cell content (but above
                    // the grid's striping). Filled in after the row is laid out.
                    let bg_idx = p.is_local.then(|| ui.painter().add(egui::Shape::Noop));
                    let mut row_rect: Option<egui::Rect> = None;
                    let track = |rect: egui::Rect, row_rect: &mut Option<egui::Rect>| {
                        *row_rect = Some(match *row_rect {
                            Some(r) => r.union(rect),
                            None => rect,
                        });
                    };

                    // Players who left the fight (died, or nexused / went out of
                    // range) have their row text dimmed so the finished (present)
                    // participants stand out at a glance.
                    let dim = (!matches!(p.end_status, ParticipantEndStatus::Present))
                        .then_some(Color32::from_gray(140));
                    let dimmed = |s: String| match dim {
                        Some(c) => RichText::new(s).color(c),
                        None => RichText::new(s),
                    };

                    // Row number and the death / nexus status icon packed into a
                    // single tight cell so the icon sits close to both the number
                    // and the player, with small equal margins. The number is
                    // right-aligned in a fixed slot so the icons line up in a
                    // column across rows regardless of 1- vs 2-digit numbers.
                    let numstat = ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 6.0;
                        ui.allocate_ui_with_layout(
                            egui::vec2(16.0, 20.0),
                            egui::Layout::right_to_left(egui::Align::Center),
                            |ui| {
                                ui.label(dimmed(format!("{}", i + 1)));
                            },
                        );
                        let (rect, resp) =
                            ui.allocate_exact_size(egui::vec2(18.0, 18.0), egui::Sense::hover());
                        match p.end_status {
                            ParticipantEndStatus::Died { grave_type } => {
                                let grave = if grave_type > 0 { grave_type } else { 1829 };
                                ctx.sprite_renderer.draw_sprite_in_rect(ui, grave, rect);
                                let tip = match get_asset_manager().grave_tier(grave_type) {
                                    Some(t) => match t.fame {
                                        Some(fame) => format!(
                                            "Died at Lvl.{} during the fight, {}/8",
                                            t.level, fame
                                        ),
                                        None => format!("Died at Lvl.{} during the fight", t.level),
                                    },
                                    None => "Died during the fight".to_string(),
                                };
                                resp.hover_tip(tip);
                            }
                            ParticipantEndStatus::Nexused => {
                                ctx.sprite_renderer.draw_sprite_in_rect(ui, 29714, rect);
                                resp.hover_tip("Left the fight (nexused or moved out of range)");
                            }
                            // An escaped fight ends because the local player left
                            // (nexused or walked out of range), yet the local row
                            // stays "Present" so it isn't dimmed. Still flag it
                            // with a nexus icon so escapes read at a glance. Keyed
                            // off the encounter's completion, not the individual
                            // phase: a completed run's concurrent aux phase (e.g.
                            // O3 Messengers) is never "killed" yet the local player
                            // did not escape.
                            ParticipantEndStatus::Present if p.is_local && local_escaped => {
                                ctx.sprite_renderer.draw_sprite_in_rect(ui, 29714, rect);
                                resp.hover_tip(
                                    "You left the fight (nexused or moved out of range)",
                                );
                            }
                            ParticipantEndStatus::Present => {}
                        }
                        if any_renderable_pet {
                            let (pet_rect, pet_resp) = ui
                                .allocate_exact_size(egui::vec2(18.0, 18.0), egui::Sense::hover());
                            if let Some(ref pet) =
                                p.pet.as_ref().filter(|pet| is_renderable_pet(pet))
                            {
                                if !ctx.sprite_renderer.draw_outlined_sprite_in_rect(
                                    ui,
                                    pet.pet_type,
                                    pet_rect,
                                ) {
                                    ctx.sprite_renderer.draw_sprite_in_rect(
                                        ui,
                                        pet.pet_type,
                                        pet_rect,
                                    );
                                }
                                let pet_name = am
                                    .object_name(pet.pet_type)
                                    .filter(|n| !n.is_empty())
                                    .unwrap_or_else(|| "Pet".to_string());
                                let tip = if pet.abilities.is_empty() {
                                    pet_name
                                } else {
                                    let abilities: Vec<&str> = pet
                                        .abilities
                                        .iter()
                                        .map(|&a| realmhound_core::api::pet_ability_name(a))
                                        .collect();
                                    format!("{pet_name}\n{}", abilities.join(" / "))
                                };
                                pet_resp.hover_tip(tip);
                            }
                        }
                    });
                    track(numstat.response.rect, &mut row_rect);

                    // Player icon + name.
                    let name_resp = ui.horizontal(|ui| {
                        let (rect, icon_resp) =
                            ui.allocate_exact_size(egui::vec2(20.0, 20.0), egui::Sense::click());
                        if p.object_type != 0 || p.skin_id != 0 {
                            let icon = if p.skin_id > 0 {
                                p.skin_id
                            } else {
                                p.object_type
                            };
                            if !ctx.sprite_renderer.draw_dyed_outlined_character_sprite(
                                ui, icon, rect, 6, p.tex1, p.tex2,
                            ) {
                                ctx.sprite_renderer
                                    .draw_sprite_in_rect(ui, p.object_type, rect);
                            }
                        }
                        // Clicking a named player's icon jumps back to the list
                        // filtered by that player. The name label stays a plain
                        // label so it remains selectable for copy/paste.
                        if !p.name.is_empty() {
                            let icon_resp = icon_resp.on_hover_text("View this player's fights");
                            if icon_resp.hovered() {
                                ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                            }
                            if icon_resp.clicked() {
                                let icon = if p.skin_id > 0 {
                                    p.skin_id
                                } else {
                                    p.object_type
                                };
                                *player_click =
                                    Some((sanitize_player_name(&p.name), icon, p.tex1, p.tex2));
                            }
                        }
                        let name = if p.name.is_empty() {
                            "(unknown)".to_string()
                        } else {
                            sanitize_player_name(&p.name)
                        };
                        // Local player keeps a white name so it stands out
                        // against the accent row highlight; departed players are
                        // dimmed regardless.
                        let text = if let Some(c) = dim {
                            RichText::new(name).color(c)
                        } else if p.is_local {
                            RichText::new(name).color(Color32::WHITE)
                        } else {
                            RichText::new(name)
                        };
                        ui.label(text);
                    });
                    track(name_resp.response.rect, &mut row_rect);

                    if self.show_dmg {
                        track(
                            ui.label(dimmed(format!("{}", p.damage))).rect,
                            &mut row_rect,
                        );
                        if pct_base > 0 {
                            let pct = (p.damage as f64 / denom as f64) * 100.0;
                            track(ui.label(dimmed(format!("{:.1}%", pct))).rect, &mut row_rect);
                        } else {
                            track(ui.label(dimmed("-".to_string())).rect, &mut row_rect);
                        }
                    }
                    if self.show_hits {
                        track(ui.label(dimmed(format!("{}", p.hits))).rect, &mut row_rect);
                    }
                    if self.show_damage_taken {
                        match p.damage_taken {
                            Some(taken) => {
                                let text = if p.damage_taken_provenance
                                    == DamageTakenProvenance::Partial
                                {
                                    format!("≥{}", taken)
                                } else {
                                    format!("{}", taken)
                                };
                                track(
                                    ui.label(dimmed(text))
                                        .hover_tip(damage_taken_tooltip(p.damage_taken_provenance))
                                        .rect,
                                    &mut row_rect,
                                );
                            }
                            None => {
                                track(
                                    ui.label(RichText::new("-").color(Color32::GRAY))
                                        .hover_tip(
                                            "No damage-taken data captured for this \
                                             player (out of range, or nothing hit them).",
                                        )
                                        .rect,
                                    &mut row_rect,
                                );
                            }
                        }
                    }
                    if self.show_hits_taken {
                        match p.damage_taken_hits {
                            Some(hits) => {
                                track(
                                    ui.label(dimmed(format!("{}", hits)))
                                        .hover_tip(
                                            "Incoming hits this player took from the \
                                             boss/enemies during the fight.",
                                        )
                                        .rect,
                                    &mut row_rect,
                                );
                            }
                            None => {
                                track(
                                    ui.label(RichText::new("-").color(Color32::GRAY))
                                        .hover_tip("Hits taken was not recorded for this fight.")
                                        .rect,
                                    &mut row_rect,
                                );
                            }
                        }
                    }
                    if self.show_damage_blocked {
                        match p.damage_blocked {
                            Some(blocked) => {
                                track(
                                    ui.label(dimmed(format!("{}", blocked)))
                                        .hover_tip(
                                            "Damage negated by your defense and other \
                                             post-defense mitigation this fight.",
                                        )
                                        .rect,
                                    &mut row_rect,
                                );
                            }
                            None => {
                                track(
                                    ui.label(RichText::new("-").color(Color32::GRAY))
                                        .hover_tip(
                                            "Damage blocked is only reconstructable for \
                                             you; remote players' mitigation is not \
                                             observable.",
                                        )
                                        .rect,
                                    &mut row_rect,
                                );
                            }
                        }
                    }
                    if show_guarded {
                        match p.guarded_damage {
                            Some(gd) => {
                                let hits = p.guarded_hits.unwrap_or(0);
                                track(
                                    ui.label(dimmed(format!("{}", gd)))
                                        .hover_tip(format!(
                                            "{} hit(s) landed while Oryx was Guarded.",
                                            hits
                                        ))
                                        .rect,
                                    &mut row_rect,
                                );
                            }
                            None => {
                                track(
                                    ui.label(RichText::new("-").color(Color32::GRAY))
                                        .hover_tip("This fight predates guarded-damage tracking.")
                                        .rect,
                                    &mut row_rect,
                                );
                            }
                        }
                    }
                    if show_guarded_pct {
                        if let Some(pct) = guarded_damage_share(p.guarded_damage, total_guarded) {
                            track(
                                ui.label(dimmed(format!("{:.1}%", pct)))
                                    .hover_tip(
                                        "Share of the party's total guarded damage \
                                         dealt by this player.",
                                    )
                                    .rect,
                                &mut row_rect,
                            );
                        } else {
                            track(
                                ui.label(RichText::new("-").color(Color32::GRAY))
                                    .hover_tip("This fight predates guarded-damage tracking.")
                                    .rect,
                                &mut row_rect,
                            );
                        }
                    }

                    // Bare gear icons (no slot frame) with rarity gems +
                    // item/enchant hover. Suppress the "Owned rarity" tooltip
                    // section: this is another player's gear, not the app-user's.
                    let gear_resp = ui.horizontal(|ui| {
                        ctx.sprite_renderer.set_hide_owned_rarity(true);
                        for (slot, &eq) in p.equipment.iter().enumerate() {
                            if eq > 0 {
                                let ench: Vec<i32> = p
                                    .equipment_enchants
                                    .get(slot)
                                    .map(|v| v.iter().map(|&e| e as i32).collect())
                                    .unwrap_or_default();
                                ctx.sprite_renderer
                                    .render_item_sprite_with_enchants_native(ui, eq, &ench, 20.0);
                            } else {
                                ui.allocate_exact_size(
                                    egui::vec2(20.0, 20.0),
                                    egui::Sense::hover(),
                                );
                            }
                        }
                        ctx.sprite_renderer.set_hide_owned_rarity(false);
                    });
                    track(gear_resp.response.rect, &mut row_rect);

                    // Tracking-accuracy badge.
                    let (label, color) = provenance_badge(p.provenance);
                    let badge = ui
                        .label(RichText::new(label).color(color).small())
                        .hover_tip(provenance_tooltip(p.provenance));
                    track(badge.rect, &mut row_rect);

                    // Paint the local-player row highlight: a semi-transparent
                    // accent band spanning the full row width, matching the
                    // filter-chip accent used elsewhere. Deferred until the whole
                    // table is laid out so the band can stretch to the table's
                    // right edge.
                    if let Some(row_rect) = row_rect {
                        table_right = table_right.max(row_rect.right());
                        if let Some(bg_idx) = bg_idx {
                            local_bands.push((bg_idx, row_rect));
                        }
                    }
                    ui.end_row();
                }

                for (bg_idx, row_rect) in local_bands {
                    let pad = ui.spacing().item_spacing.y / 2.0;
                    let pad_x = 4.0;
                    let accent = ctx.shadcn.colors().primary;
                    let fill =
                        Color32::from_rgba_unmultiplied(accent.r(), accent.g(), accent.b(), 40);
                    // Span the full table width (not the row's own last cell) so
                    // the band ends where every other row ends.
                    let band = egui::Rect::from_min_max(
                        egui::pos2(row_rect.left() - pad_x, row_rect.top() - pad),
                        egui::pos2(table_right + pad_x, row_rect.bottom() + pad),
                    );
                    ui.painter()
                        .set(bg_idx, egui::Shape::rect_filled(band, 4.0, fill));
                }

                // Footer: the total is the tracked damage, never a reconciled
                // boss-HP figure. Boss HP is not a damage denominator.
                if self.show_dmg {
                    ui.label("");
                    ui.label(RichText::new("Total").strong());
                    ui.label(RichText::new(format!("{}", attributed)).strong());
                    let pct_label = if pct_base > 0 {
                        "100.0%".to_string()
                    } else {
                        "-".to_string()
                    };
                    ui.label(RichText::new(pct_label).strong()).hover_tip(
                        "Sum of tracked damage across the shown players. Not \
                         reconciled to boss HP: rescaling, healing, and damage \
                         gating make boss HP an unreliable damage denominator.",
                    );
                    if self.show_hits {
                        ui.label(RichText::new(format!("{}", total_hits)).strong());
                    }
                    if self.show_damage_taken {
                        match total_taken {
                            Some(t) => {
                                ui.label(RichText::new(format!("{}", t)).strong());
                            }
                            None => {
                                ui.label(RichText::new("-").strong().color(Color32::GRAY));
                            }
                        }
                    }
                    if self.show_hits_taken {
                        match total_taken_hits {
                            Some(t) => {
                                ui.label(RichText::new(format!("{}", t)).strong());
                            }
                            None => {
                                ui.label(RichText::new("-").strong().color(Color32::GRAY));
                            }
                        }
                    }
                    if self.show_damage_blocked {
                        match total_blocked {
                            Some(t) => {
                                ui.label(RichText::new(format!("{}", t)).strong());
                            }
                            None => {
                                ui.label(RichText::new("-").strong().color(Color32::GRAY));
                            }
                        }
                    }
                    if show_guarded {
                        match total_guarded {
                            Some(t) => {
                                ui.label(RichText::new(format!("{}", t)).strong());
                            }
                            None => {
                                ui.label(RichText::new("-").strong().color(Color32::GRAY));
                            }
                        }
                    }
                    if show_guarded_pct {
                        if let Some(pct) = guarded_damage_share(total_guarded, total_guarded) {
                            ui.label(RichText::new(format!("{:.1}%", pct)).strong());
                        } else {
                            ui.label(RichText::new("-").strong().color(Color32::GRAY));
                        }
                    }
                    ui.label("");
                    ui.label("");
                    ui.end_row();
                }
                measured_right = table_right;
            });
        let table_width = (measured_right - table_left + 4.0).max(1.0);
        (col1_x, table_width)
    }

    /// Render a grouped multi-phase encounter: aggregated roster + Phases.
    fn render_encounter_detail(&mut self, ui: &mut egui::Ui, ctx: &mut PanelContext, run_id: &str) {
        // Hydrate on demand when the opened run changes.
        if self.encounter.as_ref().map(|e| e.run_id.as_str()) != Some(run_id) {
            if let Some(db) = ctx.combat_database {
                self.encounter = db
                    .encounter_detail(run_id)
                    .ok()
                    .flatten()
                    .map(std::sync::Arc::new);
            }
            // Default-expand the main (last real boss) section so its breakdown
            // is visible immediately on open.
            if let Some(enc) = &self.encounter {
                let am = get_asset_manager();
                let anchor = enc
                    .phases
                    .iter()
                    .find(|p| p.boss_object_type == enc.anchor_object_type)
                    .or_else(|| {
                        enc.phases
                            .iter()
                            .filter(|p| !am.is_treasure_crate(p.boss_object_type))
                            .last()
                    })
                    .or_else(|| enc.phases.last());
                if let Some(anchor) = anchor {
                    self.expanded_phases.insert(anchor.id);
                }
            }
        }

        let shadcn = ctx.shadcn;
        let clip_phase_id = match ctx.clip.as_ref().map(|clip| &clip.target) {
            Some(crate::image_clip::ClipTarget::CombatEncounterPhase {
                run_id: clip_run,
                phase_id,
            }) if clip_run == run_id => Some(*phase_id),
            _ => None,
        };
        let clip_mode = clip_phase_id.is_some();
        let has_o3 = self.encounter.as_ref().is_some_and(|enc| {
            enc.phases
                .iter()
                .any(|phase| phase.boss_object_type == O3_BOSS_TYPE)
        });
        let (has_prev, has_next) = self.selection_neighbours();
        let mut go_back = false;
        let mut go_prev = false;
        let mut go_next = false;
        shadcn.header_band(ui, shadcn.secondary_header_fill(), |ui| {
            shadcn.band_row(ui, |ui| {
                if shadcn.btn(ui, "← Back").clicked() {
                    go_back = true;
                }
                if ui
                    .add_enabled(has_prev, egui::Button::new("<< Previous"))
                    .clicked()
                {
                    go_prev = true;
                }
                if ui
                    .add_enabled(has_next, egui::Button::new("Next >>"))
                    .clicked()
                {
                    go_next = true;
                }
                ui.checkbox(&mut self.show_dmg, "DMG");
                ui.checkbox(&mut self.show_hits, "Hits landed");
                ui.checkbox(&mut self.show_damage_taken, "Damage taken");
                ui.checkbox(&mut self.show_hits_taken, "Hits taken");
                ui.checkbox(&mut self.show_damage_blocked, "Damage blocked");
                if has_o3 {
                    ui.checkbox(&mut self.show_guarded_pct, "% of guarded dmg");
                }
            });
        });
        if go_back {
            self.selected = None;
            self.encounter = None;
            return;
        }
        if go_prev {
            self.navigate_selection(-1);
            return;
        }
        if go_next {
            self.navigate_selection(1);
            return;
        }

        let Some(enc) = self.encounter.clone() else {
            empty_state(ui, "Encounter unavailable", None);
            return;
        };

        let mut player_click: Option<(String, i32, u32, u32)> = None;

        // When the Treasure crates category is filtered out, crate phases folded
        // into a dungeon card must not appear inside it either. An
        // empty filter set means "show all"; NO_GROUPS_KEY (hide all) also hides
        // crates.
        let hide_crates = !self.filter_groups.is_empty()
            && !self
                .filter_groups
                .contains(BossGroup::TreasureCrate.as_str());
        let mut visible_phases: Vec<&FightRecord> = enc
            .phases
            .iter()
            .filter(|p| !(hide_crates && get_asset_manager().is_treasure_crate(p.boss_object_type)))
            .collect();

        // The main dungeon boss: the run anchor (last real boss), else the last
        // non-crate phase. Its section auto-expands and shows the "Main" badge.
        // The latest row of that object type is the anchor phase itself, since a
        // single boss can be recorded under several rows (re-detections).
        let am = get_asset_manager();
        let anchor_id: Option<i64> = enc
            .phases
            .iter()
            .rev()
            .find(|p| p.boss_object_type == enc.anchor_object_type)
            .or_else(|| {
                enc.phases
                    .iter()
                    .filter(|p| !am.is_treasure_crate(p.boss_object_type))
                    .last()
            })
            .or_else(|| enc.phases.last())
            .map(|p| p.id);

        // Display order: the main boss is the top row -- it is what the run was
        // fought for, and a reader looks for it first -- with every other phase
        // below it. A treasure-crate (side-room) phase is the one exception and may
        // stay above the main boss, collapsed like any other row. Below the top the
        // previous order holds (latest phase first), so the rows still read
        // bottom-to-top as the party fought them: an earlier phase can flush after a
        // later one (e.g. a Moonlight Village dancer suspended and folded at the
        // run's end), and it must not jump above the boss the run finished on.
        let rank = |p: &FightRecord| -> u8 {
            if am.is_treasure_crate(p.boss_object_type) {
                0
            } else if Some(p.id) == anchor_id {
                1
            } else {
                2
            }
        };
        visible_phases.sort_by(|a, b| {
            rank(a)
                .cmp(&rank(b))
                .then(b.started_at.cmp(&a.started_at))
                .then(b.ended_at.cmp(&a.ended_at))
        });
        let clip_phases: Vec<&FightRecord>;
        let phases_to_show: &[&FightRecord] = if let Some(phase_id) = clip_phase_id {
            clip_phases = visible_phases
                .iter()
                .copied()
                .filter(|phase| phase.id == phase_id)
                .collect();
            &clip_phases
        } else {
            &visible_phases
        };

        // Anchor sprite for the header icon: the main boss above.
        let icon_type = enc
            .phases
            .iter()
            .find(|p| Some(p.id) == anchor_id)
            .map(|p| p.boss_object_type)
            .unwrap_or(enc.anchor_object_type);

        // Header title = the main boss's name (falls back to the curated
        // encounter name). This keeps a boss name visible on multi-boss cards.
        let header_title = enc
            .phases
            .iter()
            .find(|p| Some(p.id) == anchor_id)
            .map(|p| p.boss_name.clone())
            .filter(|n| !n.trim().is_empty())
            .unwrap_or_else(|| enc.display_name.clone());

        // Headline-only encounters (e.g. Towering Perfection) always show the
        // curated anchor's picture and name, even when only escaping segments
        // were damaged and the anchor phase itself never appeared as a row. The
        // stored run encounter id can be a "dungeon_run" sentinel, so resolve the
        // real encounter from the member phase types.
        let (icon_type, header_title) = enc
            .phases
            .iter()
            .find_map(|p| realmhound_core::assets::encounter_for_boss_type(p.boss_object_type))
            .filter(|e| realmhound_core::assets::encounter_headline_only(e.id))
            .map(|e| (e.anchor_type, e.display_name.to_string()))
            .unwrap_or((icon_type, header_title));

        let clip_offset = ctx.clip.as_ref().map(|clip| clip.offset.y).unwrap_or(0.0);
        let mut area = if clip_mode {
            ScrollArea::vertical()
                .id_salt("image_clip_combat_scroll")
                .auto_shrink([false, false])
                .scroll_bar_visibility(
                    egui::containers::scroll_area::ScrollBarVisibility::AlwaysHidden,
                )
                .vertical_scroll_offset(clip_offset)
        } else {
            ScrollArea::vertical()
                .id_salt("combat_history_run_detail")
                .auto_shrink([false, false])
        };
        if !clip_mode {
            if let Some(delta) = self.detail_scroll_delta.take() {
                area = area.vertical_scroll_offset((self.detail_scroll_offset + delta).max(0.0));
            }
        }

        // The sub-tab row stays above the scrolling card, the same as a single fight.
        let local = enc.roster.iter().find(|p| p.is_local);
        self.render_performance_subtabs(ui, ctx, local);

        let mut clip_content_width: Option<f32> = None;
        let scroll_out = area.show(ui, |ui| {
            // --- Header: stylized boss HP bar + meta ---
            let portal_map = get_dungeon_portal_map();
            let portal_id = portal_map.get_portal_id(&enc.dungeon).unwrap_or(0);

            // The HP bar reflects the main boss identified above.
            let (anchor_start, anchor_max, anchor_damage) = enc
                .phases
                .iter()
                .find(|p| Some(p.id) == anchor_id)
                .map(|p| {
                    (
                        p.boss_start_hp as i64,
                        p.boss_max_hp as i64,
                        p.total_damage(),
                    )
                })
                .unwrap_or((0, 0, 0));

            let bar_inset = self.draw_boss_hp_bar(
                ui,
                ctx.sprite_renderer,
                portal_id,
                icon_type,
                anchor_start,
                anchor_max,
                anchor_damage,
                enc.shatters_hm,
            );

            ui.add_space(6.0);
            ui.horizontal(|ui| {
                ui.add_space(bar_inset);
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.y = 2.0;
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 6.0;
                        ui.label(RichText::new(&header_title).size(18.0).strong());
                        let (state, color) = if enc.killed {
                            ("Completed", Color32::from_rgb(120, 200, 120))
                        } else {
                            ("Escaped", Color32::GRAY)
                        };
                        ui.label(RichText::new(state).color(color).small());
                    });
                    // location · date time (no dot between date and time so the
                    // start time doesn't read as a duration), then the two
                    // durations on their own labeled lines.
                    let datetime_s = match Local.timestamp_millis_opt(enc.started_at).single() {
                        Some(dt) => dt.format("%Y-%m-%d %H:%M").to_string(),
                        None => "-".to_string(),
                    };
                    ui.label(
                        RichText::new(format!(
                            "{}  ·  {}",
                            dungeon_display_name(
                                portal_map,
                                &enc.dungeon,
                                RunModes {
                                    leisurely: enc.leisurely,
                                    petless: enc.petless,
                                    hard_mode: enc.shatters_hm || enc.spectral_hm,
                                },
                            ),
                            datetime_s,
                        ))
                        .color(Color32::GRAY),
                    );
                    let tokens = enc
                        .phases
                        .first()
                        .map(|p| p.dungeon_modifiers.as_slice())
                        .unwrap_or(&[]);
                    draw_dungeon_mod_rows(ui, ctx.sprite_renderer, tokens);
                    ui.label(
                        RichText::new(format!(
                            "Active combat time: {}",
                            fmt_duration(enc.active_duration_ms())
                        ))
                        .color(Color32::GRAY),
                    )
                    .hover_tip(
                        "Sum of each big boss's fight duration - active combat only, \
                         excluding add-on rows and travel/idle time between bosses.",
                    );
                    ui.label(
                        RichText::new(format!(
                            "Total dungeon time: {}",
                            fmt_duration(enc.total_dungeon_ms())
                        ))
                        .color(Color32::GRAY),
                    )
                    .hover_tip(
                        "Wall-clock time from entering the dungeon to the final \
                         boss death, including minion clear and travel between bosses.",
                    );
                    // Moonlight Village spirits: each spirit released at the
                    // end of a dance (or Umi) phase is one object, and the
                    // run total sets the dungeon's loot tier. Shown per side
                    // because the dancers and Umi have separate thresholds.
                    let dancer_spirits: i32 = enc
                        .phases
                        .iter()
                        // Sage Genji / Dancer Miko / Drummer Kaguya.
                        .filter(|p| matches!(p.boss_object_type, 20450..=20452))
                        .map(|p| p.spirits)
                        .sum();
                    let umi_spirits: i32 = enc
                        .phases
                        .iter()
                        .filter(|p| p.boss_object_type == 20493)
                        .map(|p| p.spirits)
                        .sum();
                    for (label, count, umi, tip) in [
                        (
                            "Total spirits collected (Dancers): ",
                            dancer_spirits,
                            false,
                            "Moonlight Village spirits collected from Sage Genji, \
                                 Dancer Miko and Drummer Kaguya. This total sets the \
                                 dancers' loot tier (Tier 4 from 78, Tier 3 from 58, \
                                 Tier 2 from 40) and the odds of the Kitsune Umi \
                                 encounter. A Leisurely Mode dance is scored on Umi's \
                                 lower thresholds instead.",
                        ),
                        (
                            "Total spirits collected (Umi): ",
                            umi_spirits,
                            true,
                            "Moonlight Village spirits collected during the \
                                 Kitsune Umi phases, scored on their own, lower tier \
                                 thresholds (Tier 4 from 48, Tier 3 from 36, Tier 2 \
                                 from 24).",
                        ),
                    ] {
                        if count <= 0 {
                            continue;
                        }
                        // Tier the total earned: 4 is the best, and a Leisurely
                        // Mode dance shares Umi's thresholds.
                        let text = spirit_total_label(label, count, enc.leisurely, umi);
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 4.0;
                            let (rect, _) = ui
                                .allocate_exact_size(egui::vec2(16.0, 16.0), egui::Sense::hover());
                            draw_spirit_sprite(ctx.sprite_renderer, ui, umi, rect);
                            ui.label(RichText::new(text).color(Color32::GRAY))
                                .hover_tip(tip);
                        });
                    }
                    let enc_close_calls = enc.total_close_calls();
                    if enc_close_calls > 0 {
                        let cc_char_id = enc
                            .phases
                            .iter()
                            .find_map(|p| (p.local_char_id != 0).then_some(p.local_char_id))
                            .unwrap_or(0);
                        // A dead character keeps its last-seen appearance from the
                        // graveyard; for one missing from the cache entirely (e.g.
                        // another account's) fall back to the local player's stored
                        // roster appearance so the icon keeps its skin/dyes.
                        let cc_vis =
                            crate::panels::character_appearance(&ctx.account_data, cc_char_id)
                                .or_else(|| {
                                    enc.roster.iter().find(|p| p.is_local).and_then(|p| {
                                        let icon_id = if p.skin_id > 0 {
                                            p.skin_id
                                        } else {
                                            p.object_type
                                        };
                                        (icon_id != 0).then_some((icon_id, p.tex1, p.tex2))
                                    })
                                });
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 4.0;
                            ui.label(
                                RichText::new(format!("Close calls: {}", enc_close_calls))
                                    .color(Color32::GRAY),
                            );
                            if let Some((icon, t1, t2)) = cc_vis {
                                let (rect, _) = ui.allocate_exact_size(
                                    egui::vec2(20.0, 20.0),
                                    egui::Sense::hover(),
                                );
                                ctx.sprite_renderer
                                    .draw_dyed_outlined_character_sprite_colored_outline(
                                        ui,
                                        icon,
                                        rect,
                                        8,
                                        t1,
                                        t2,
                                        Some(Color32::from_rgba_unmultiplied(255, 0, 0, 128)),
                                        Color32::from_rgb(255, 0, 0),
                                    );
                            }
                        })
                        .response
                        .hover_tip(
                            "Times you dropped to 20% HP or below during this run \
                             (deaths included).",
                        );
                    }
                    if visible_phases.len() > 1 {
                        ui.label(
                            RichText::new(format!("{} phases grouped", visible_phases.len()))
                                .color(Color32::from_rgb(180, 150, 90))
                                .small(),
                        );
                    }
                    // Participants: finished / total. "Finished" means the player
                    // was still present when the fight ended (did not nexus, move
                    // out of range, or die).
                    let finished = enc
                        .roster
                        .iter()
                        .filter(|p| matches!(p.end_status, ParticipantEndStatus::Present))
                        .count();
                    let total = enc.roster.len();
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 3.0;
                        ui.label(RichText::new("Participants:").color(Color32::GRAY).small());
                        ui.label(
                            RichText::new(format!("{}", finished))
                                .color(Color32::GRAY)
                                .small(),
                        )
                        .hover_tip(
                            "Players who finished the fight (were still present \
                             when it ended).",
                        );
                        ui.label(RichText::new("/").color(Color32::GRAY).small());
                        ui.label(
                            RichText::new(format!("{}", total))
                                .color(Color32::GRAY)
                                .small(),
                        )
                        .hover_tip("Players who participated in the fight.");
                    });
                });
            });

            // The encounter's header -- icons, boss bar, run details, participants
            // -- ends here, as it does on a single-fight card.
            ui.add_space(6.0);
            ctx.shadcn.full_width_separator(ui);
            ui.add_space(4.0);

            if self.show_performance {
                // One foldable block per boss, under the header the Team Overview
                // rows use. A run-wide aggregate mixed the phases into a total
                // that reconciled with no single roster row.
                let mut shown = false;
                for phase in phases_to_show {
                    if !clip_mode && !phase.participants.iter().any(|p| p.is_local) {
                        continue;
                    }
                    shown = true;
                    self.render_boss_performance(
                        ui,
                        ctx,
                        &enc,
                        phase,
                        anchor_id,
                        run_id,
                        clip_mode,
                        &mut clip_content_width,
                    );
                }
                if !shown {
                    // A phase can be hidden from the roster list while the run
                    // still has a local row, so fall back to the run-wide view.
                    if let Some(aggregate) = self.aggregated_performance_fight(&enc) {
                        // The fallback is the run shown as one section, so it gets
                        // the same single rounded box a one-boss card does.
                        let width = section_divider_width(ui);
                        clear_divider_rows(ui);
                        let card = section_frame(ui).show(ui, |ui| {
                            ui.set_min_width(width);
                            self.render_my_performance(ui, ctx, &aggregate, width);
                        });
                        paint_divider_rows(ui, card.response.rect.shrink(CARD_PADDING));
                        clip_content_width = Some(card.response.rect.width());
                    } else {
                        ui.label(
                            RichText::new("No local-player row was recorded for this run.")
                                .color(Color32::GRAY),
                        );
                    }
                }
                return;
            }

            for phase in phases_to_show {
                let expanded = clip_mode || self.expanded_phases.contains(&phase.id);
                let arrow = if expanded { "▼" } else { "▶" };
                // A killed grouped encounter means every constituent phase was
                // cleared; transition bosses (e.g. Cult Hideout cultists) lock at
                // a threshold and never trip the per-object kill rule, so surface
                // them as Completed here rather than Escaped.
                let (state, scolor) = if phase.killed || enc.killed {
                    ("Completed", Color32::from_rgb(120, 200, 120))
                } else {
                    ("Escaped", Color32::GRAY)
                };
                let phase_name = match phase.aux_member_count {
                    Some(count) if count > 0 => format!("{} x{count}", phase.boss_name),
                    _ => phase.boss_name.clone(),
                };
                // An uncapped boss (Moonlight Village mechanics bosses) has no
                // finite HP, so its row shows the party's total damage instead
                // of an HP fraction. Its spirit tally is split out so the
                // spirit sprite can precede the count.
                let (phase_stats, phase_spirits) = boss_row_stats_parts(
                    phase.boss_object_type,
                    phase.boss_start_hp,
                    phase.boss_max_hp,
                    phase.total_damage(),
                    phase.spirits,
                );
                let header = format!("{arrow}  {phase_name}   {phase_stats}");
                ui.horizontal(|ui| {
                    if !clip_mode {
                        crate::image_clip::clip_button_labeled(
                            ui,
                            crate::image_clip::ClipTarget::CombatEncounterPhase {
                                run_id: run_id.to_string(),
                                phase_id: phase.id,
                            },
                            ctx.image_clip,
                        );
                    }
                    if phase.boss_object_type != 0 {
                        let (rect, _) =
                            ui.allocate_exact_size(egui::vec2(22.0, 22.0), egui::Sense::hover());
                        draw_boss_sprite(
                            ctx.sprite_renderer,
                            ui,
                            phase.boss_object_type,
                            phase.shatters_hm,
                            rect,
                        );
                    }
                    if ui.add(egui::Button::new(header).frame(false)).clicked() {
                        if expanded {
                            self.expanded_phases.remove(&phase.id);
                        } else {
                            self.expanded_phases.insert(phase.id);
                        }
                    }
                    if let Some(spirits) = phase_spirits {
                        let (rect, _) =
                            ui.allocate_exact_size(egui::vec2(16.0, 16.0), egui::Sense::hover());
                        draw_spirit_sprite(
                            ctx.sprite_renderer,
                            ui,
                            phase.boss_object_type == MV_UMI_TYPE,
                            rect,
                        );
                        ui.label(format!("Spirits {spirits}"));
                    }
                    ui.label(fmt_duration(phase.duration_ms()));
                    ui.label(RichText::new(state).color(scolor).small());
                    // Kitsune Umi is an optional boss: a card she is the only
                    // boss of still headlines on her, but she is never the
                    // run's "Main".
                    let show_main = Some(phase.id) == anchor_id
                        && !am.is_treasure_crate(phase.boss_object_type)
                        && phase.boss_object_type != MV_UMI_TYPE;
                    if show_main {
                        ui.label(
                            RichText::new("Main")
                                .color(Color32::from_rgb(0xff, 0xc1, 0x00))
                                .small()
                                .strong(),
                        )
                        .hover_tip("Main dungeon boss (shown in the HP bar above).");
                    }
                });
                if expanded {
                    ui.add_space(2.0);
                    let (loot_x, table_width) = self.render_participant_table(
                        ui,
                        ctx,
                        &phase.participants,
                        &format!("phase_table_{}", phase.id),
                        // Scope the "you left" nexus marker to escaped *sections*
                        // of an escaped run: a completed mini-boss like Beisa
                        // must not read as nexused just because O3 was escaped,
                        // and a completed run (whose aux section is never
                        // "killed") must not flag at all.
                        !enc.killed && !phase.killed,
                        phase.boss_object_type == O3_BOSS_TYPE,
                        &mut player_click,
                    );
                    clip_content_width =
                        Some(clip_content_width.map_or(table_width, |w| w.max(table_width)));
                    self.render_boss_loot(
                        ui,
                        ctx,
                        &FightSelection::Encounter(run_id.to_string()),
                        Some(phase.boss_object_type),
                        loot_x,
                    );
                    ui.add_space(6.0);
                }
            }
        });
        if clip_mode {
            if let Some(clip) = ctx.clip.as_mut() {
                clip.report.viewport_rect = scroll_out.inner_rect;
                clip.report.viewport_size = scroll_out.inner_rect.size();
                clip.report.content_size = scroll_out.content_size;
                clip.report.applied_offset = scroll_out.state.offset;
                clip.report.content_width = clip_content_width;
            }
        } else {
            self.detail_scroll_offset = scroll_out.state.offset.y;
        }
        if let Some((name, icon, tex1, tex2)) = player_click {
            self.apply_player_click(name, icon, tex1, tex2);
        }
    }
}

impl Panel for CombatHistoryPanel {
    fn show(&mut self, ui: &mut egui::Ui, ctx: &mut PanelContext) -> Vec<AppAction> {
        let Some(db) = ctx.combat_database else {
            empty_state(
                ui,
                "Combat history unavailable",
                Some("The combat database could not be opened yet."),
            );
            return Vec::new();
        };

        self.maybe_refresh(db, ctx.loot_database, ctx.data_revs, ui.ctx());

        match self.selected.clone() {
            Some(FightSelection::Single(id)) => self.render_detail(ui, ctx, id),
            Some(FightSelection::Encounter(run_id)) => {
                self.render_encounter_detail(ui, ctx, &run_id)
            }
            None => self.render_list(ui, ctx),
        }
        if std::mem::take(&mut self.pending_combat_mutated) {
            vec![AppAction::CombatDbMutated]
        } else {
            Vec::new()
        }
    }
}

/// Assign each unique loot-drop id to exactly one fight: the temporally closest
/// kill. `windows[i]` is fight `i`'s `(started_at, ended_at)` in ms; each
/// `candidates` entry is `(fight_index, drop_id, drop_timestamp)`. A drop inside
/// a fight's `[start, end]` has distance 0, otherwise the distance is the gap to
/// the nearer edge. Ties prefer the more recent kill (larger `ended_at`), since a
/// bag registers at or just after the kill that dropped it. Returns a map of
/// `drop_id -> chosen fight index`.
///
/// This stops one bag being shown on every neighbouring card when several
/// same-encounter kills (e.g. back-to-back Skull Shrines) have overlapping loot
/// windows.
fn assign_drops_exclusive(
    windows: &[(i64, i64)],
    candidates: &[(usize, i64, i64)],
) -> HashMap<i64, usize> {
    fn distance((start, end): (i64, i64), ts: i64) -> i64 {
        if ts < start {
            start - ts
        } else if ts > end {
            ts - end
        } else {
            0
        }
    }
    // id -> (fight index, distance, ended_at)
    let mut best: HashMap<i64, (usize, i64, i64)> = HashMap::new();
    for &(idx, id, ts) in candidates {
        let Some(&window) = windows.get(idx) else {
            continue;
        };
        let dist = distance(window, ts);
        let ended = window.1;
        match best.get(&id) {
            Some(&(_, best_dist, best_ended)) => {
                if dist < best_dist || (dist == best_dist && ended > best_ended) {
                    best.insert(id, (idx, dist, ended));
                }
            }
            None => {
                best.insert(id, (idx, dist, ended));
            }
        }
    }
    best.into_iter()
        .map(|(id, (idx, _, _))| (id, idx))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::{
        assign_drops_exclusive, boost_source_with, boss_bar_label, boss_row_hp_label,
        boss_row_stats_parts, condensed_boosts, dungeon_display_name, fight_ritual_id,
        guarded_damage_share, spirit_total_label, BoostIcon, RunModes, SourceOracle,
    };
    use realmhound_core::assets::get_dungeon_portal_map;
    use realmhound_core::combat::BoostWindow;

    #[test]
    fn a_fight_names_the_ritual_tier_it_was_fought_under() {
        // The tier is part of the fight's own record, so the card can render the
        // ritual a fight was fought under even after the character has switched it
        // off -- which clears the character's own recorded tier.
        let with_tier = [boost(
            "Blood Ritual",
            0,
            1,
            0,
            5_000,
            "character state:tier-a",
        )];
        assert_eq!(fight_ritual_id(&with_tier), Some("tier-a"));
        // A fight recorded before the tier was stored carries the plain source, so
        // the card shows no ritual rather than inventing one.
        let legacy = [boost("Blood Ritual", 0, 1, 0, 5_000, "character state")];
        assert_eq!(fight_ritual_id(&legacy), None);
        // No window, or one that only fell: nothing was on.
        assert_eq!(fight_ritual_id(&[]), None);
        let falling = [boost("Blood Ritual", 1, 0, 0, 5_000, "expired")];
        assert_eq!(fight_ritual_id(&falling), None);
    }

    /// A rising boost window, the shape the tracker records for a buff landing.
    fn boost(stat: &str, from: i32, to: i32, start: i64, end: i64, source: &str) -> BoostWindow {
        boost_item(stat, from, to, start, end, source, None)
    }

    /// The same, with the resolved source item the tracker records alongside a
    /// named source (used for the effect icon).
    fn boost_item(
        stat: &str,
        from: i32,
        to: i32,
        start: i64,
        end: i64,
        source: &str,
        source_item: Option<i32>,
    ) -> BoostWindow {
        BoostWindow {
            start_offset_ms: start,
            end_offset_ms: end,
            stat: stat.to_string(),
            from,
            to,
            source: source.to_string(),
            source_item,
        }
    }

    #[test]
    fn repeated_boosts_from_one_source_condense_into_a_single_row() {
        // A gear proc that lands every few seconds writes a row per occurrence; the
        // table must show one row for it with the durations summed.
        let boosts = [
            boost(
                "Attack",
                61,
                69,
                0,
                6_000,
                "external (ally buff, pet, or status) [inferred]",
            ),
            boost(
                "Attack",
                61,
                69,
                28_000,
                34_000,
                "external (ally buff, pet, or status) [inferred]",
            ),
            boost(
                "Attack",
                61,
                69,
                60_000,
                66_000,
                "external (ally buff, pet, or status) [inferred]",
            ),
        ];
        let rows = condensed_boosts(&boosts);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].effect, "ATT ↑");
        assert_eq!(rows[0].amount(), "+8");
        assert_eq!(rows[0].duration_ms, 18_000);
        assert_eq!(rows[0].source, "Ally buff");
    }

    #[test]
    fn the_recorded_source_item_drives_the_icon_not_its_name() {
        // The tracker stores the exact item id next to the source, so the icon can
        // never drift to the shiny variant of an item the player never used -- the
        // display-name lookup is shared by both variants.
        let boosts = [boost_item(
            "Speed",
            54,
            59,
            0,
            5_000,
            "Beryl Treat",
            Some(0x45E6),
        )];
        let rows = condensed_boosts(&boosts);
        assert_eq!(rows[0].source, "Beryl Treat");
        assert!(matches!(rows[0].icon, BoostIcon::Item(0x45E6)));
    }

    #[test]
    fn unexplained_sources_are_named_for_what_they_are() {
        // A rise nothing local explains is an ally's aura -- except Weak, which
        // monsters apply. A gear proc keeps the enchantment and item it came from.
        let boosts = [
            boost("Damaging", 0, 1, 0, 60_000, "Ally buff"),
            boost("Weak", 0, 1, 5_000, 23_000, "Enemy debuff"),
            boost(
                "Attack",
                61,
                69,
                0,
                29_000,
                "Attack Boost IV (Staff of The Vital Unity proc)",
            ),
        ];
        let rows = condensed_boosts(&boosts);
        assert_eq!(rows[0].source, "Ally buff");
        assert_eq!(rows[1].source, "Enemy debuff");
        assert_eq!(
            rows[2].source,
            "Attack Boost IV (Staff of The Vital Unity proc)"
        );
    }

    #[test]
    fn one_source_per_row_and_a_varying_amount_reads_as_a_range() {
        // The same stat from two different sources stays two rows: they are
        // separate effects even though the stat is the same.
        let boosts = [
            boost(
                "Defense",
                42,
                47,
                0,
                57_000,
                "external (ally buff, pet, or status) [inferred]",
            ),
            boost(
                "Defense",
                47,
                57,
                59_000,
                150_000,
                "external (ally buff, pet, or status) [inferred]",
            ),
            boost(
                "Attack",
                61,
                69,
                0,
                5_000,
                "consumable (Sporous Spray Spell) [inferred]",
            ),
        ];
        let rows = condensed_boosts(&boosts);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].effect, "DEF ↑");
        // 5 then 10: shown as the range the proc spanned, not two rows.
        assert_eq!(rows[0].amount(), "+5…+10");
        assert_eq!(rows[1].source, "Sporous Spray Spell");
    }

    #[test]
    fn the_boost_companion_stat_does_not_double_a_base_stat_row() {
        // `ATT boost` (stat 48) moves with `Attack` for the same event, so it must
        // not add a second row -- nor a second contribution to the held time.
        let boosts = [
            boost(
                "Attack",
                61,
                69,
                0,
                5_000,
                "consumable (Sporous Spray Spell) [inferred]",
            ),
            boost(
                "ATT boost",
                1,
                9,
                0,
                5_000,
                "consumable (Sporous Spray Spell) [inferred]",
            ),
        ];
        let rows = condensed_boosts(&boosts);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].effect, "ATT ↑");
        assert_eq!(rows[0].duration_ms, 5_000);
        // On its own (the base stat did not move) it still surfaces.
        let lone = [boost(
            "ATT boost",
            1,
            9,
            0,
            5_000,
            "external (ally buff, pet, or status) [inferred]",
        )];
        let rows = condensed_boosts(&lone);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].effect, "ATT boost ↑");
        assert_eq!(rows[0].amount(), "+8");
    }

    #[test]
    fn condition_boosts_show_their_damage_multiplier() {
        let boosts = [
            boost(
                "Damaging",
                0,
                1,
                0,
                40_000,
                "external (ally buff, pet, or status) [inferred]",
            ),
            boost(
                "Damaging",
                0,
                1,
                124_000,
                140_000,
                "external (ally buff, pet, or status) [inferred]",
            ),
            boost(
                "Weak",
                0,
                1,
                6_000,
                8_000,
                "external (ally buff, pet, or status) [inferred]",
            ),
            boost(
                "Invisible",
                0,
                1,
                228_000,
                228_000,
                "consumable (Beryl Treat) [inferred]",
            ),
        ];
        let rows = condensed_boosts(&boosts);
        assert_eq!(
            rows.len(),
            2,
            "the zero-duration phantom condition is dropped"
        );
        assert_eq!(rows[0].effect, "Damaging");
        assert_eq!(rows[0].amount(), "×1.25");
        assert_eq!(rows[0].duration_ms, 56_000);
        assert_eq!(rows[1].amount(), "×0.5");
        assert_eq!(rows[1].source, "Enemy debuff");
        assert!(
            rows.iter().all(|r| r.effect != "Invisible"),
            "a condition held for no time is a mask artifact, not a buff"
        );
    }

    /// Stands in for the game data, which is not on disk in tests.
    struct FixtureOracle;

    impl SourceOracle for FixtureOracle {
        fn id_for_name(&self, name: &str) -> Option<i32> {
            match name {
                "Sporous Spray Spell" => Some(0x0BE7),
                "Beryl Treat" => Some(0x45E6),
                _ => None,
            }
        }

        fn declares(&self, item: i32, stat: &str) -> bool {
            match item {
                // A spell deals nova damage; it declares no Attack.
                0x0BE7 => false,
                // Beryl Treat raises Speed for 300s and applies no condition.
                0x45E6 => stat == "Speed",
                _ => true,
            }
        }
    }

    #[test]
    fn a_legacy_source_the_item_cannot_cause_is_relabelled() {
        // Rows written by an older build name whatever the player had just used,
        // which is how a spell came to own an Attack boost, and a treat drunk near
        // a teammate's Paladin came to own a Damaging one.
        let oracle = FixtureOracle;
        assert_eq!(
            boost_source_with(
                &oracle,
                "consumable (Sporous Spray Spell) [inferred]",
                None,
                "Attack",
            ),
            ("Ally buff".to_string(), None)
        );
        assert_eq!(
            boost_source_with(
                &oracle,
                "consumable (Beryl Treat) [inferred]",
                None,
                "Damaging",
            ),
            ("Ally buff".to_string(), None)
        );
        // A hex-only row is re-checked the same way.
        assert_eq!(
            boost_source_with(
                &oracle,
                "local item use (0x0BE7) [inferred]",
                None,
                "Attack"
            ),
            ("Ally buff".to_string(), None)
        );
        // Weak is applied by monsters, and both wordings read the same.
        assert_eq!(
            boost_source_with(
                &oracle,
                // Stored form: commas become spaces when the row is written.
                "external (ally buff  pet  or status) [inferred]",
                None,
                "Weak",
            ),
            ("Enemy debuff".to_string(), None)
        );
        // A source the item does declare is kept exactly as recorded.
        assert_eq!(
            boost_source_with(
                &oracle,
                "consumable (Beryl Treat) [inferred]",
                None,
                "Speed",
            ),
            ("Beryl Treat".to_string(), Some(0x45E6))
        );
        // An id recorded on the window was checked when the fight was written, and
        // a gear proc names an item that need not declare the boost itself, so
        // those rows are trusted as they stand.
        assert_eq!(
            boost_source_with(
                &oracle,
                "consumable (Sporous Spray Spell) [inferred]",
                Some(0x0BE7),
                "Attack",
            ),
            ("Sporous Spray Spell".to_string(), Some(0x0BE7))
        );
    }

    #[test]
    fn closing_transitions_are_not_listed_as_their_own_boost() {
        // A buff's expiry is a falling window; listing it would double every row.
        let boosts = [
            boost(
                "Speed",
                54,
                59,
                0,
                30_000,
                "consumable (Beryl Treat) [inferred]",
            ),
            boost("Speed", 59, 54, 30_000, 40_000, "expired"),
        ];
        let rows = condensed_boosts(&boosts);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].effect, "SPD ↑");
        assert_eq!(rows[0].duration_ms, 30_000);
    }

    #[test]
    fn mv_boss_rows_split_out_the_spirit_tally() {
        // A dancer that collected spirits splits the tally out, so the spirit
        // sprite can be drawn directly before the count.
        assert_eq!(
            boss_row_stats_parts(20450, 360_000, 360_000, 328_071, 24),
            ("Damage 328,071  ·  ".to_string(), Some(24))
        );
        // No spirits: the row keeps the plain damage text.
        assert_eq!(
            boss_row_stats_parts(20451, 360_000, 360_000, 1_000, 0),
            ("Damage 1,000".to_string(), None)
        );
        // Umi is an MV boss too, so her row splits the same way.
        assert_eq!(
            boss_row_stats_parts(20493, 360_000, 360_000, 893_980, 50),
            ("Damage 893,980  ·  ".to_string(), Some(50))
        );
        // Ordinary bosses keep their HP label and never split.
        assert_eq!(
            boss_row_stats_parts(45073, 50, 100, 0, 0),
            ("HP 50/100".to_string(), None)
        );
    }

    #[test]
    fn spirit_totals_show_the_loot_tier_they_earned() {
        let dancers = "Total spirits collected (Dancers): ";
        let umi = "Total spirits collected (Umi): ";
        assert_eq!(
            spirit_total_label(dancers, 88, false, false),
            "Total spirits collected (Dancers): 88 (Tier:4)"
        );
        assert_eq!(
            spirit_total_label(dancers, 45, false, false),
            "Total spirits collected (Dancers): 45 (Tier:2)"
        );
        // Umi is scored on her own, lower thresholds.
        assert_eq!(
            spirit_total_label(umi, 50, false, true),
            "Total spirits collected (Umi): 50 (Tier:4)"
        );
        // A Leisurely Mode dance shares Umi's thresholds.
        assert_eq!(
            spirit_total_label(dancers, 50, true, false),
            "Total spirits collected (Dancers): 50 (Tier:4)"
        );
        assert_eq!(
            spirit_total_label(dancers, 50, false, false),
            "Total spirits collected (Dancers): 50 (Tier:2)"
        );
        // An empty tally names no tier (the line is hidden anyway).
        assert_eq!(
            spirit_total_label(dancers, 0, false, false),
            "Total spirits collected (Dancers): 0"
        );
    }

    #[test]
    fn run_modes_are_appended_to_the_dungeon_name() {
        let portal_map = get_dungeon_portal_map();
        let modes = |leisurely: bool, petless: bool, hard_mode: bool| RunModes {
            leisurely,
            petless,
            hard_mode,
        };
        // Moonlight Village's modes, in the order the card lists them.
        assert_eq!(
            dungeon_display_name(portal_map, "Moonlight Village", modes(true, false, false)),
            "Moonlight Village (Leisure)"
        );
        assert_eq!(
            dungeon_display_name(portal_map, "Moonlight Village", modes(true, true, false)),
            "Moonlight Village (Leisure, Petless)"
        );
        assert_eq!(
            dungeon_display_name(portal_map, "Moonlight Village", modes(false, true, false)),
            "Moonlight Village (Petless)"
        );
        assert_eq!(
            dungeon_display_name(portal_map, "Moonlight Village", modes(false, false, false)),
            "Moonlight Village"
        );
        // Every other dungeon ignores the Moonlight Village modes (they are never
        // set for them), and hard mode appends on its own. Spectral
        // Penitentiary's hard mode is the same tag as the Shatters'.
        for dungeon in ["The Shatters", "Spectral Penitentiary"] {
            assert_eq!(
                dungeon_display_name(portal_map, dungeon, modes(false, false, false)),
                dungeon
            );
            assert_eq!(
                dungeon_display_name(portal_map, dungeon, modes(false, false, true)),
                format!("{dungeon} (HM)")
            );
        }
        // The run-level modes are independent and can combine.
        assert_eq!(
            dungeon_display_name(portal_map, "The Shatters", modes(true, true, true)),
            "The Shatters (Leisure, Petless, HM)"
        );
    }

    #[test]
    fn mv_boss_bar_reads_damage_over_infinity() {
        // The top bar labels an uncapped boss by the party's damage against an
        // unlimited pool, and stays a full bar.
        assert_eq!(
            boss_bar_label(20450, 720_000, 720_000, 515_998).as_deref(),
            Some("515,998 / ∞")
        );
        // Ordinary bosses keep the start/max HP label; no HP -> no label.
        assert_eq!(
            boss_bar_label(0x10E4, 8_000, 12_000, 12_000).as_deref(),
            Some("8,000 / 12,000")
        );
        assert_eq!(boss_bar_label(0x10E4, 0, 0, 0), None);
    }

    #[test]
    fn mv_boss_row_shows_damage_and_spirits() {
        // The row header drops the HP fraction for an uncapped boss and prints
        // the summed damage once, plus collected spirits when any were released.
        assert_eq!(
            boss_row_hp_label(20452, 720_000, 720_000, 511_088, 0),
            "Damage 511,088"
        );
        assert_eq!(
            boss_row_hp_label(20452, 720_000, 720_000, 511_088, 8),
            "Damage 511,088  ·  Spirits 8"
        );
        assert_eq!(
            boss_row_hp_label(0x10E4, 8_000, 12_000, 12_000, 0),
            "HP 8000/12000"
        );
    }

    #[test]
    fn bag_after_third_kill_links_only_to_that_fight() {
        // Three back-to-back Skull Shrine kills (~1 min apart, ~9s each). A single
        // white bag drops just after the third kill; with 1 min pre / 10 min post
        // windows all three fights list it as a candidate.
        let windows = [(0, 9_000), (60_000, 69_000), (120_000, 129_000)];
        let bag_ts = 150_000; // ~21s after the third kill ends
        let candidates = [
            (0usize, 42i64, bag_ts),
            (1usize, 42i64, bag_ts),
            (2usize, 42i64, bag_ts),
        ];
        let chosen = assign_drops_exclusive(&windows, &candidates);
        assert_eq!(chosen.get(&42), Some(&2));
    }

    #[test]
    fn bag_inside_a_fight_window_links_to_that_fight() {
        let windows = [(0, 9_000), (60_000, 69_000), (120_000, 129_000)];
        let bag_ts = 65_000; // inside fight 1
        let candidates = [
            (0usize, 7i64, bag_ts),
            (1usize, 7i64, bag_ts),
            (2usize, 7i64, bag_ts),
        ];
        let chosen = assign_drops_exclusive(&windows, &candidates);
        assert_eq!(chosen.get(&7), Some(&1));
    }

    #[test]
    fn distinct_bags_keep_their_own_closest_fight() {
        let windows = [(0, 9_000), (60_000, 69_000)];
        let candidates = [
            (0usize, 1i64, 10_000), // just after fight 0
            (1usize, 1i64, 10_000),
            (0usize, 2i64, 70_000), // just after fight 1
            (1usize, 2i64, 70_000),
        ];
        let chosen = assign_drops_exclusive(&windows, &candidates);
        assert_eq!(chosen.get(&1), Some(&0));
        assert_eq!(chosen.get(&2), Some(&1));
    }

    #[test]
    fn equal_distance_prefers_more_recent_kill() {
        // Bag exactly between two kills; distances tie -> the later kill wins.
        let windows = [(0, 10_000), (30_000, 40_000)];
        let bag_ts = 20_000; // 10s after fight 0 end, 10s before fight 1 start
        let candidates = [(0usize, 5i64, bag_ts), (1usize, 5i64, bag_ts)];
        let chosen = assign_drops_exclusive(&windows, &candidates);
        assert_eq!(chosen.get(&5), Some(&1));
    }

    #[test]
    fn guarded_damage_share_is_relative_to_the_party_total() {
        assert_eq!(guarded_damage_share(Some(25), Some(100)), Some(25.0));
        assert_eq!(guarded_damage_share(Some(0), Some(100)), Some(0.0));
        assert_eq!(guarded_damage_share(None, Some(100)), None);
        assert_eq!(guarded_damage_share(Some(0), Some(0)), None);
        assert_eq!(guarded_damage_share(Some(5), None), None);
    }
}

#[cfg(test)]
mod my_performance_summons_tests {
    use super::{group_summons, summon_source_labels};
    use realmhound_core::combat::SummonContribution;

    fn summon(object_id: i32, object_type: i32, damage: i64, hits: u64) -> SummonContribution {
        SummonContribution {
            object_id,
            pet_type: 0,
            is_pet: false,
            object_type,
            source_item: 0,
            source_enchants: Vec::new(),
            damage,
            hits,
        }
    }

    fn pet(object_id: i32, pet_type: i32, damage: i64, hits: u64) -> SummonContribution {
        SummonContribution {
            object_id,
            pet_type,
            is_pet: true,
            object_type: 0,
            source_item: 0,
            source_enchants: Vec::new(),
            damage,
            hits,
        }
    }

    /// A Summoner mace spawns a fresh Bear per use, so the table must not list one
    /// row per instance: the split that matters is between entity types.
    #[test]
    fn summons_group_by_entity_type_and_sum_their_instances() {
        let rows = vec![
            summon(157, 0x89b1, 3110, 8),
            summon(158, 0x89b1, 2678, 7),
            summon(159, 0x89b1, 1967, 5),
            summon(160, 0x2222, 4530, 15),
            summon(161, 0x2222, 4042, 14),
            summon(162, 0x3333, 1110, 3),
        ];
        let grouped = group_summons(&rows);
        assert_eq!(grouped.len(), 3, "three entity types");
        // Highest combined damage first, matching the per-instance order.
        assert_eq!(grouped[0].object_type, 0x2222);
        assert_eq!(grouped[0].damage, 8572);
        assert_eq!(grouped[0].hits, 29);
        assert_eq!(grouped[1].object_type, 0x89b1);
        assert_eq!(grouped[1].damage, 7755);
        assert_eq!(grouped[1].hits, 20);
        assert_eq!(grouped[2].object_type, 0x3333);
        assert_eq!(grouped[2].damage, 1110);
    }

    /// Pets are named by their skin, so two pets of the same skin are one row, and
    /// a pet never merges with a summon whose object type happens to be zero.
    #[test]
    fn pets_group_by_skin_and_stay_apart_from_unknown_summons() {
        let rows = vec![
            pet(201, 12_345, 300, 10),
            pet(202, 12_345, 200, 5),
            pet(203, 999, 50, 2),
            summon(301, 0, 400, 8),
            summon(302, 0, 100, 2),
        ];
        let grouped = group_summons(&rows);
        assert_eq!(
            grouped.len(),
            3,
            "skin 12345, skin 999, and the unknown summon"
        );
        assert_eq!(grouped[0].is_pet, true);
        assert_eq!(grouped[0].pet_type, 12_345);
        assert_eq!(grouped[0].damage, 500);
        assert_eq!(grouped[0].hits, 15);
        // Rows recorded before the type was stored carry 0 and collapse into the
        // single generic row they were already labelled with.
        let unknown = grouped.iter().find(|g| !g.is_pet).unwrap();
        assert_eq!(unknown.object_type, 0);
        assert_eq!(unknown.damage, 500);
        assert_eq!(unknown.hits, 10);
    }

    /// One creature, two items: a `Summon Bear` resolved to the Sovereign Mace in
    /// one phase and to its `(SB)` twin in another must not merge into a row that
    /// claims both, and the same item with different enchants is two rows of its
    /// own -- while the same item and enchants still collapse.
    #[test]
    fn summons_split_by_the_item_that_created_them() {
        let mut first = summon(157, 0x89b1, 3110, 8);
        first.source_item = 0x3849;
        first.source_enchants = vec![338];
        let mut second = summon(158, 0x89b1, 2678, 7);
        second.source_item = 0x9581;
        second.source_enchants = vec![338];
        let mut third = summon(159, 0x89b1, 1967, 5);
        third.source_item = 0x3849;
        third.source_enchants = vec![];
        let mut fourth = summon(160, 0x89b1, 900, 3);
        fourth.source_item = 0x3849;
        fourth.source_enchants = vec![338];
        let grouped = group_summons(&[first, second, third, fourth]);
        assert_eq!(grouped.len(), 3, "two items and two enchant sets");
        // The mace with enchant 338 owns both of its instances.
        let mace = grouped
            .iter()
            .find(|g| g.source_item == 0x3849 && g.source_enchants == vec![338])
            .expect("the enchanted mace row");
        assert_eq!(mace.damage, 4010);
        assert_eq!(mace.hits, 11);
        // The same item with no enchants is its own row.
        assert!(grouped
            .iter()
            .any(|g| g.source_item == 0x3849 && g.source_enchants.is_empty() && g.hits == 5));
        // The twin never absorbs the mace's damage, and vice versa.
        assert!(grouped
            .iter()
            .any(|g| g.source_item == 0x9581 && g.damage == 2678));
    }

    /// One name covering several item types -- an item with its `(SB)` or shiny
    /// variants -- reads as one source, which is what makes "from Sovereign Mace"
    /// possible instead of "from 2 items".
    #[test]
    fn sources_deduplicate_by_item_name() {
        let sources = vec![
            realmhound_core::assets::SummonSource {
                item_type: 0x3849,
                item_name: "Sovereign Mace".into(),
                trigger: realmhound_core::assets::SummonTrigger::Use,
                chance: 1.0,
                deals_damage: true,
                lifetime_ms: 0,
            },
            realmhound_core::assets::SummonSource {
                item_type: 0x9581,
                item_name: "Sovereign Mace".into(),
                trigger: realmhound_core::assets::SummonTrigger::Use,
                chance: 1.0,
                deals_damage: true,
                lifetime_ms: 0,
            },
        ];
        let (names, tooltip) = summon_source_labels(&sources);
        assert_eq!(names, vec!["Sovereign Mace".to_string()]);
        assert_eq!(tooltip, "Summoned by Sovereign Mace (on use)");

        // A chance-based proc says so, and several unrelated items list.
        let sources = vec![
            realmhound_core::assets::SummonSource {
                item_type: 0x6102,
                item_name: "Soul's Guidance".into(),
                trigger: realmhound_core::assets::SummonTrigger::OnShoot,
                chance: 0.15,
                deals_damage: false,
                lifetime_ms: 0,
            },
            realmhound_core::assets::SummonSource {
                item_type: 0x8114,
                item_name: "Yarn Ball".into(),
                trigger: realmhound_core::assets::SummonTrigger::Use,
                chance: 1.0,
                deals_damage: false,
                lifetime_ms: 0,
            },
        ];
        let (names, tooltip) = summon_source_labels(&sources);
        assert_eq!(names.len(), 2);
        assert!(
            tooltip.contains("Soul's Guidance (on shoot, 15% chance)"),
            "{tooltip}"
        );
        assert!(tooltip.contains("Yarn Ball (on use)"), "{tooltip}");

        // Nothing declares the creature: no suffix, no hover.
        let (names, tooltip) = summon_source_labels(&[]);
        assert!(names.is_empty());
        assert!(tooltip.is_empty());
    }
}

#[cfg(test)]
mod async_date_filter_tests {
    use super::*;
    use realmhound_core::combat::CompletedFight;

    fn fight_at(started_at: i64, boss_name: &str) -> CompletedFight {
        CompletedFight {
            started_at,
            ended_at: started_at + 30_000,
            dungeon: "The Shatters".to_string(),
            dungeon_entered_at: None,
            dungeon_modifiers: Vec::new(),
            map_seed: 1,
            boss_object_type: 8200,
            boss_name: boss_name.to_string(),
            boss_max_hp: 100_000,
            boss_start_hp: 100_000,
            local_object_id: 1,
            local_char_id: 1,
            killed: true,
            reached_zero: true,
            joined_late: false,
            encounter_id: None,
            encounter_run_id: None,
            local_close_calls: 0,
            aux_member_count: None,
            spirits: 0,
            boss_uptime_ms: 30_000,
            leisurely: false,
            petless: false,
            spectral_hm: false,
            shatters_hm: false,
            boosts: Vec::new(),
            abilities: Vec::new(),
            participants: Vec::new(),
        }
    }

    fn settle_list(
        panel: &mut CombatHistoryPanel,
        reader: &CombatDatabase,
        revs: crate::panels::DataRevisions,
        ctx: &egui::Context,
    ) {
        let deadline = Instant::now() + std::time::Duration::from_secs(5);
        loop {
            panel.maybe_refresh(reader, None, revs, ctx);
            if !panel.needs_refresh && !panel.list_slot.is_pending() {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "combat history async list load did not settle"
            );
            // Advance wall clock between frames so relative DateFilter bounds change.
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    #[test]
    fn relative_date_filter_settles_and_recovers_after_none_to_all() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("combat.db");
        let mut writer = CombatDatabase::open_writer(&path).unwrap();
        let now_ms = Local::now().timestamp_millis();
        let three_days_ago_ms = now_ms - chrono::Duration::days(3).num_milliseconds();
        writer
            .insert_fight(&fight_at(three_days_ago_ms, "Old Boss"))
            .unwrap();
        writer
            .insert_fight(&fight_at(now_ms, "Today Boss"))
            .unwrap();
        let reader = CombatDatabase::open_reader_at(&path).unwrap();

        let mut panel = CombatHistoryPanel::default();
        panel.combat_db_path = path;
        let ctx = egui::Context::default();
        let revs = crate::panels::DataRevisions {
            combat: 1,
            ..Default::default()
        };

        // Baseline: AllTime loads both fights.
        settle_list(&mut panel, &reader, revs, &ctx);
        assert_eq!(panel.summaries.len(), 2);

        // Switching to Today must apply asynchronously without dropping or respawning.
        panel.filter_date = DateFilter::Today;
        panel.needs_refresh = true;
        let req_before = panel.list_request_id;
        settle_list(&mut panel, &reader, revs, &ctx);
        assert_eq!(panel.list_request_id, req_before + 1);
        assert_eq!(panel.summaries.len(), 1);
        assert_eq!(panel.summaries[0].boss_name, "Today Boss");

        // Selecting None clears the list; returning to All while Today is active
        // must repopulate with today's fight.
        panel.filter_groups.clear();
        panel.filter_groups.insert(NO_GROUPS_KEY);
        panel.needs_refresh = true;
        settle_list(&mut panel, &reader, revs, &ctx);
        assert!(panel.summaries.is_empty());

        panel.filter_groups.clear();
        panel.needs_refresh = true;
        settle_list(&mut panel, &reader, revs, &ctx);
        assert_eq!(panel.summaries.len(), 1);
        assert_eq!(panel.summaries[0].boss_name, "Today Boss");

        // Async "Select All" under Today must also accept its result across ticks.
        panel.pending_select_all = true;
        let filter_key = panel.current_filter_key();
        let query = panel.current_query();
        panel.dispatch_selections_load(filter_key, query, &ctx);
        let deadline = Instant::now() + std::time::Duration::from_secs(5);
        while panel.pending_select_all {
            std::thread::sleep(std::time::Duration::from_millis(5));
            panel.maybe_refresh(&reader, None, revs, &ctx);
            assert!(
                Instant::now() < deadline,
                "async selections load did not settle"
            );
        }
        assert_eq!(panel.selected_for_delete.len(), 1);
    }
}
