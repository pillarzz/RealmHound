//! Live Feed panel - unified activity stream combining loot drops, boss callouts, and party alerts.
//!
//! This panel consolidates the most important in-game events into a single, real-time feed.

use crate::ui_ext::HoverTooltipExt;
use std::collections::{HashMap, HashSet, VecDeque};

use chrono::{DateTime, Local, Utc};
use eframe::egui::{self, Color32, RichText, ScrollArea, Ui};
use realmhound_core::{
    assets::get_dungeon_portal_map,
    dungeon_modifiers::{ModDanger, ModType, OutlineKind},
    dust::{DustAmounts, DustState, DustType},
    loot::{LootBagType, LootDropRecord, LootItemRecord, ProcessedLootDrop, ProcessedLootItem},
    thanks::{self, AreaUnlockKind},
};

use crate::panels::chat::ChatType;
use crate::panels::loot_filters::{render_filter_bar, LootFilters, PropertyFilters};
use crate::panels::{AppAction, Panel, PanelContext};
use crate::processing::realm_discovery::{
    DiscoveryEvent, ABSENCE_TIMEOUT, CRYSTAL_TYPE, JAILER_TYPE, TOTALIA_TYPE,
};
use crate::rendering::emotes::{self, EmoteSegment, EMOTE_PADDING};
use crate::rendering::modifier_chips::{
    self, ModChip, DIMITUS_OBJECT_ID, WHITE_BAG_OBJECT_ID, XP_BOOSTER_OBJECT_ID,
};
use crate::rendering::{EmbeddedIcon, SpriteRenderer};
use crate::shadcn_ui::Shadcn;
use crate::tab_icons::{TabIconSprite, TAB_ICON_SIZE};

/// Maximum number of entries to keep in the feed.
const MAX_FEED_ENTRIES: usize = 100;
const INACTIVE_CALLOUT_TEXT: Color32 = Color32::from_gray(120);
const INACTIVE_CALLOUT_SPRITE: Color32 = Color32::from_gray(110);
/// Green used for the right-aligned callout previews in the Live Feed, matching
/// the dungeon and boss callout previews.
const CALLOUT_PREVIEW_COLOR: Color32 = Color32::from_rgb(150, 230, 150);
const CRYSTAL_STALE_AFTER: std::time::Duration = std::time::Duration::from_secs(300);

/// Which hover tooltip a pinned warning row shows. The season row gets a rich
/// icon + colour-coded breakdown of the end-of-season storage transfer rules;
/// the others have none.
enum PinnedTooltip {
    None,
    SeasonTransfer,
}

/// Estimated dungeon portal join window. The portal spawn time isn't in any
/// packet we receive, so we count down from local entry; the true joinable
/// window is always somewhat shorter than this upper bound.
pub(crate) const DUNGEON_JOIN_WINDOW: std::time::Duration = std::time::Duration::from_secs(30);

/// Window during which a repeated boss callout for the same boss is suppressed.
/// Kept short: it exists only to collapse near-duplicate spawn packets (the same
/// `.new.` taunt arriving twice, or a straggler just after a realm-join replay).
/// Fast, repeatable encounters (e.g. Skull Shrine) legitimately respawn within a
/// minute, so a long window would swallow genuine new spawns -- each distinct
/// spawn must notify. The Mysterious Crystal's multi-line flavor text is handled
/// separately via its realm-scoped discovery entry.
const BOSS_CALL_DEDUP_WINDOW: chrono::Duration = chrono::Duration::seconds(5);

/// Feature flag: Enable active encounters display at top of live feed.
/// Disabled pending user feedback - shows realm bosses/events as sprites.
const ENABLE_ACTIVE_ENCOUNTERS: bool = false;

/// A single entry in the live feed.
#[derive(Debug, Clone)]
pub enum FeedEntry {
    /// Loot drop entry (reuses ProcessedLootDrop from loot tracking)
    Loot(LootEntry),
    /// Boss callout entry (Oryx announcements)
    BossCall(BossCallEntry),
    /// Kick alert for banned player in party
    KickAlert(KickAlertEntry),
    /// Watchlist alert for watched player in party
    WatchAlert(WatchAlertEntry),
    /// Dungeon entered (name + modifiers)
    Dungeon(DungeonEntry),
    /// A forge-dust type just reached capacity.
    DustFull(DustFullEntry),
    /// Class exaltation progress increased.
    Exaltation(ExaltationEntry),
    /// Direct message (whisper) received.
    DirectMessage(DmEntry),
    /// `/who` roster capture.
    WhoRoster(WhoRosterEntry),
    /// Generic warning entry with colored outline.
    Warning(WarningEntry),
    /// Public dungeon key-pop ("Opened by <player>").
    KeyPop(KeyPopEntry),
    /// Special area unlock (Incantation / Rune / Vial pop).
    AreaUnlock(AreaUnlockEntry),
}

impl FeedEntry {
    /// Replace the row's display time (recovered rows keep the worker's time).
    fn set_timestamp(&mut self, timestamp: DateTime<Local>) {
        match self {
            FeedEntry::Loot(entry) => {
                entry.timestamp = timestamp;
                entry.record.timestamp = timestamp.timestamp_millis();
            }
            FeedEntry::BossCall(entry) => entry.timestamp = timestamp,
            FeedEntry::KickAlert(entry) => entry.timestamp = timestamp,
            FeedEntry::WatchAlert(entry) => entry.timestamp = timestamp,
            FeedEntry::Dungeon(entry) => entry.timestamp = timestamp,
            FeedEntry::DustFull(entry) => entry.timestamp = timestamp,
            FeedEntry::Exaltation(entry) => entry.timestamp = timestamp,
            FeedEntry::DirectMessage(entry) => entry.timestamp = timestamp,
            FeedEntry::WhoRoster(entry) => entry.timestamp = timestamp,
            FeedEntry::Warning(entry) => entry.timestamp = timestamp,
            FeedEntry::KeyPop(entry) => entry.timestamp = timestamp,
            FeedEntry::AreaUnlock(entry) => entry.timestamp = timestamp,
        }
    }

    /// Keep the worker's observation time for the run timer origin.
    fn set_entered_at(&mut self, instant: std::time::Instant) {
        if let FeedEntry::Dungeon(entry) = self {
            entry.entered_at = instant;
        }
    }
}

/// Loot drop entry data.
#[derive(Debug, Clone)]
pub struct LootEntry {
    /// Timestamp when the drop occurred
    pub timestamp: DateTime<Local>,
    /// Bag type
    pub bag_type: LootBagType,
    /// Items in the bag (for `PropertyFilters::matches_items`)
    pub items: Vec<ProcessedLootItem>,
    /// Precomputed `LootDropRecord` for the shared card renderer (zero per-frame cloning).
    pub record: LootDropRecord,
}

impl LootEntry {
    /// Create a LootEntry from a ProcessedLootDrop.
    pub fn from_drop(drop: &ProcessedLootDrop) -> Self {
        let timestamp = chrono::DateTime::from_timestamp_millis(drop.timestamp)
            .map(|utc| utc.with_timezone(&chrono::Local))
            .unwrap_or_else(chrono::Local::now);
        let record = LootDropRecord {
            id: 0,
            timestamp: timestamp.timestamp_millis(),
            dungeon: drop.player.dungeon.clone(),
            map_seed: 0,
            char_id: drop.player.char_id,
            char_name: drop.player.name.clone(),
            class_id: drop.player.class_id,
            skin_id: drop.player.skin_id,
            tex1: drop.player.tex1,
            tex2: drop.player.tex2,
            fame: drop.player.fame,
            is_seasonal: drop.player.is_seasonal,
            exalt_bonus: drop.player.exalt_bonus as i32,
            loot_drop_active: false,
            loot_tier_active: false,
            bag_type: drop.bag_type.id(),
            mob_type: drop.mob_type,
            display_object_type: drop.mob_type,
            mob_name: drop.mob_name.clone(),
            items: drop
                .items
                .iter()
                .map(|it| LootItemRecord {
                    id: 0,
                    drop_id: 0,
                    slot: it.slot,
                    item_id: it.item_id,
                    item_name: it.item_name.clone(),
                    enchant_count: it.enchant_ids.len() as i32,
                    enchant_ids: String::new(),
                    parsed_enchant_ids: it.enchant_ids.clone(),
                })
                .collect(),
        };
        Self {
            timestamp,
            bag_type: drop.bag_type,
            items: drop.items.clone(),
            record,
        }
    }
}

/// Boss callout entry data.
#[derive(Debug, Clone)]
pub struct BossCallEntry {
    /// Timestamp when the callout occurred
    pub timestamp: DateTime<Local>,
    /// Boss object ID (for sprite rendering)
    pub boss_id: i32,
    /// Boss name / announcement text
    pub boss_name: String,
    /// Server name at time of callout (e.g., "EUWest")
    pub server_name: Option<String>,
    /// Realm name at time of callout (e.g., "Medusa")
    pub realm_name: Option<String>,
    /// True once this callout has been superseded (e.g. a later Alien Invasion
    /// wave spawned in the same realm). Expired entries fade out and are no
    /// longer copyable, like expired dungeons.
    pub expired: bool,
    discovery: Option<DiscoveryEntry>,
}

#[derive(Debug, Clone)]
struct DiscoveryEntry {
    scope: u64,
    object_id: Option<i32>,
    packet_seen: bool,
    defeated: bool,
    absent_since: Option<std::time::Instant>,
    last_message: Option<std::time::Instant>,
    stopped_elapsed: Option<std::time::Duration>,
}

impl DiscoveryEntry {
    fn stale_at(&self) -> Option<std::time::Instant> {
        if self.packet_seen {
            self.absent_since.map(|at| at + ABSENCE_TIMEOUT)
        } else {
            self.last_message.map(|at| at + CRYSTAL_STALE_AFTER)
        }
    }

    fn message_elapsed(&self) -> Option<std::time::Duration> {
        self.stopped_elapsed
            .or_else(|| self.last_message.map(|at| at.elapsed()))
    }

    fn stop_timer(&mut self, at: std::time::Instant) {
        if self.stopped_elapsed.is_none() {
            self.stopped_elapsed = self
                .last_message
                .map(|last_message| at.saturating_duration_since(last_message));
        }
    }
}

impl BossCallEntry {
    /// Create a new boss callout entry.
    pub fn new(
        boss_id: i32,
        boss_name: String,
        server_name: Option<String>,
        realm_name: Option<String>,
    ) -> Self {
        Self {
            timestamp: Local::now(),
            boss_id,
            boss_name,
            server_name,
            realm_name,
            expired: false,
            discovery: None,
        }
    }
}

/// Kick alert entry data.
#[derive(Debug, Clone)]
pub struct KickAlertEntry {
    /// Timestamp when the alert was triggered
    pub timestamp: DateTime<Local>,
    /// Name of the banned player
    pub player_name: String,
    /// Whether this is from a join request (vs already in party)
    pub is_join_request: bool,
}

impl KickAlertEntry {
    /// Create a new kick alert entry.
    pub fn new(player_name: String) -> Self {
        Self {
            timestamp: Local::now(),
            player_name,
            is_join_request: false,
        }
    }

    /// Create a kick alert for a join request from a banned player.
    pub fn join_request(player_name: String) -> Self {
        Self {
            timestamp: Local::now(),
            player_name,
            is_join_request: true,
        }
    }
}

/// Watchlist alert entry data.
#[derive(Debug, Clone)]
pub struct WatchAlertEntry {
    pub timestamp: DateTime<Local>,
    pub player_name: String,
    pub is_join_request: bool,
}

impl WatchAlertEntry {
    pub fn new(player_name: String) -> Self {
        Self {
            timestamp: Local::now(),
            player_name,
            is_join_request: false,
        }
    }

    pub fn join_request(player_name: String) -> Self {
        Self {
            timestamp: Local::now(),
            player_name,
            is_join_request: true,
        }
    }
}

/// Dust-full notification entry: a forge-dust type just reached capacity.
#[derive(Debug, Clone)]
pub struct DustFullEntry {
    /// Timestamp when the dust type filled up.
    pub timestamp: DateTime<Local>,
    /// Whether the account is seasonal (true) or regular (false).
    pub is_seasonal: bool,
    /// The dust type that filled up.
    pub dust_type: DustType,
}

impl DustFullEntry {
    /// Create a new dust-full entry.
    pub fn new(is_seasonal: bool, dust_type: DustType) -> Self {
        Self {
            timestamp: Local::now(),
            is_seasonal,
            dust_type,
        }
    }

    /// Account label for display ("Seasonal" or "Regular").
    pub fn account_label(&self) -> &'static str {
        if self.is_seasonal {
            "Seasonal"
        } else {
            "Regular"
        }
    }
}

/// Exaltation progress gain notification entry.
#[derive(Debug, Clone)]
pub struct ExaltationEntry {
    /// Timestamp when the exaltation update was observed.
    pub timestamp: DateTime<Local>,
    /// Class object type ID (e.g., 798 for Knight).
    pub class_type: i32,
    /// The stat that increased.
    pub stat: realmhound_core::api::ExaltationStat,
    /// Capped raw completions after the gain (0..=75).
    pub current: u32,
    /// Effective capped completions gained (>= 1).
    pub delta: u32,
    /// True when this gain crossed into a new exaltation tier (1/5..=5/5).
    pub is_milestone: bool,
}

impl ExaltationEntry {
    pub fn new(
        class_type: i32,
        stat: realmhound_core::api::ExaltationStat,
        current: u32,
        delta: u32,
        is_milestone: bool,
    ) -> Self {
        Self {
            timestamp: Local::now(),
            class_type,
            stat,
            current,
            delta,
            is_milestone,
        }
    }

    /// Sprite object ID: stat potion on a milestone, Exaltation Banner otherwise.
    pub fn icon_item_id(&self) -> i32 {
        if self.is_milestone {
            self.stat.potion_item_id()
        } else {
            self.stat.banner_item_id()
        }
    }

    /// Format the text segments: `(prefix, progress_text, delta_text, is_exalted)`.
    /// Incremental: `"{Class}: {Stat} progress {level}/5"`, `"{num}/{total}"`, `"(+{delta})"`.
    /// Milestone: `"{Class}: {Stat} increased! {level}/5"`, `"{num}/{total}"` or `"EXALTED"`, `"(+{delta})"`.
    pub fn format_parts(&self) -> (String, String, String, bool) {
        let class_name =
            realmhound_core::api::CharacterClass::from_id(self.class_type as u16).name();
        let (level, progress, max_progress) =
            realmhound_core::stats::exalt_proficiency::stat_tier_progress(self.current);
        let exalted = level >= 5;
        let kind = if self.is_milestone {
            "increased!"
        } else {
            "progress"
        };
        let prefix = format!("{class_name}: {} {kind} {level}/5", self.stat.label());
        let progress_text = if exalted {
            "EXALTED".to_string()
        } else {
            format!("{progress}/{max_progress}")
        };
        let delta_text = format!("(+{})", self.delta);
        (prefix, progress_text, delta_text, exalted)
    }

    /// Plain-text summary of the entry.
    #[cfg(test)]
    pub fn format_summary(&self) -> String {
        let (prefix, progress_text, delta_text, _) = self.format_parts();
        format!("{prefix} {progress_text} {delta_text}")
    }
}

/// Direct-message (whisper) entry data.
#[derive(Debug, Clone)]
pub struct DmEntry {
    /// Timestamp when the message was received.
    pub timestamp: DateTime<Local>,
    /// Sender name.
    pub sender: String,
    /// Message content.
    pub text: String,
}

impl DmEntry {
    /// Create a new DM entry.
    pub fn new(sender: String, text: String) -> Self {
        Self {
            timestamp: Local::now(),
            sender,
            text,
        }
    }
}

/// `/who` roster entry data.
#[derive(Debug, Clone)]
pub struct WhoRosterEntry {
    /// Timestamp when the roster was captured.
    pub timestamp: DateTime<Local>,
    /// Player names, sorted alphabetically (case-insensitive).
    pub names: Vec<String>,
}

impl WhoRosterEntry {
    /// Create a new roster entry from already-parsed names.
    pub fn new(names: Vec<String>) -> Self {
        Self {
            timestamp: Local::now(),
            names,
        }
    }
}

/// Public dungeon key-pop entry data. Unlike dungeon entries, key pops are
/// observed (not entered by the local player), so they stay clickable and never
/// expire.
#[derive(Debug, Clone)]
pub struct KeyPopEntry {
    /// Timestamp when the key was popped.
    pub timestamp: DateTime<Local>,
    /// Dungeon key object id for sprite rendering.
    pub key_id: i32,
    /// Resolved dungeon display name.
    pub dungeon_name: String,
    /// Name of the player who opened the dungeon.
    pub opener: String,
    /// Whether to offer a "Thanks ..." callout. False when the local player
    /// opened the key (thanking yourself makes no sense).
    pub thankable: bool,
}

impl KeyPopEntry {
    /// Create a new key-pop entry.
    pub fn new(key_id: i32, dungeon_name: String, opener: String, thankable: bool) -> Self {
        Self {
            timestamp: Local::now(),
            key_id,
            dungeon_name,
            opener,
            thankable,
        }
    }

    /// The custom "Thanks <opener> for the key!" clipboard callout, or `None`
    /// when the local player opened the key.
    pub fn callout(&self, template: &str) -> Option<String> {
        self.thankable
            .then(|| thanks::assemble_single(template, thanks::DEFAULT_KEY_POP, &self.opener))
            .flatten()
            .filter(|text| !text.is_empty())
    }
}

/// Special "area unlock" entry: an immediate single-item pop (Wine Cellar
/// Incantation or Vial of Pure Darkness) or the combined Lost Halls Rune
/// monuments shown on Oryx's Sanctuary entry. Renders each contribution's item
/// icon next to its popper and assembles the current custom thanks message on
/// demand.
#[derive(Debug, Clone)]
pub struct AreaUnlockEntry {
    /// Timestamp when the entry was created.
    pub timestamp: DateTime<Local>,
    /// Entry title (e.g. "Wine Cellar unlocked", "Sanctuary runes").
    pub title: String,
    /// Which custom "thank you" template this entry uses.
    pub kind: AreaUnlockKind,
    /// One `(item_id, popper)` per contributing pop, in display order.
    pub contributions: Vec<(i32, String)>,
    /// Non-local contributors as `(rune type, popper)`, in pop order. Empty when
    /// the local player was the (only) opener, so there is nobody to thank.
    pub thanks: Vec<(String, String)>,
}

impl AreaUnlockEntry {
    /// Create a new area-unlock entry. These never expire so the thanks callout
    /// stays copyable indefinitely.
    pub fn new(
        title: String,
        kind: AreaUnlockKind,
        contributions: Vec<(i32, String)>,
        thanks: Vec<(String, String)>,
    ) -> Self {
        Self {
            timestamp: Local::now(),
            title,
            kind,
            contributions,
            thanks,
        }
    }

    /// Whether this entry has somebody to thank.
    pub fn has_thanks(&self) -> bool {
        !self.thanks.is_empty()
    }

    /// Assemble the clipboard callout from the current custom templates.
    /// `None` when the local player popped the unlock alone.
    pub fn callout(&self, messages: &AreaUnlockThanks<'_>) -> Option<String> {
        match self.kind {
            AreaUnlockKind::Inc => {
                thanks::assemble_single(messages.inc, thanks::DEFAULT_INC, &self.thanks.first()?.1)
            }
            AreaUnlockKind::Vial => thanks::assemble_single(
                messages.vial,
                thanks::DEFAULT_VIAL,
                &self.thanks.first()?.1,
            ),
            AreaUnlockKind::Runes => thanks::assemble_runes(messages.runes, &self.thanks),
        }
    }
}

/// Borrowed custom "thank you" templates used to assemble an area-unlock
/// message.
pub struct AreaUnlockThanks<'a> {
    pub inc: &'a str,
    pub vial: &'a str,
    pub runes: &'a str,
}

/// Parse a `/who` reply into a sorted, de-duplicated player list.
///
/// The server text looks like `Players online (14): alice, bob, carol`. Returns
/// `None` for any text that is not a `/who` reply. A reply with an empty roster
/// (`Players online (0): `) yields `Some(vec![])`. Names are sorted
/// case-insensitively.
pub(crate) fn parse_who_roster(text: &str) -> Option<Vec<String>> {
    let trimmed = text.trim();
    if !trimmed.starts_with("Players online (") {
        return None;
    }
    let colon = trimmed.find("):")?;
    let list = trimmed[colon + 2..].trim();

    let mut names: Vec<String> = list
        .split(',')
        .map(|n| n.trim())
        .filter(|n| !n.is_empty())
        .map(|n| n.to_string())
        .collect();

    names.sort_by_key(|n| n.to_lowercase());
    names.dedup_by_key(|n| n.to_lowercase());
    Some(names)
}

/// Parse a `/server` reply into `(server_name, optional_realm_name)`.
///
/// The in-game `/server` command prints one line identifying the current server
/// and location, e.g. `EUWest {"k":"NexusPortal.Horizon"}` in a realm or
/// `EUWest {"k":"Nexus"}` in the Nexus / Vault / hub. Legacy/plain replies use
/// `EUWest NexusPortal.Meridian`, `EUWest Nexus`, or `USNorthWest Reverie`.
/// Returns `None` for any line that is not a recognizable `/server` reply.
fn parse_server_command(text: &str) -> Option<(String, Option<String>)> {
    let trimmed = text.trim();
    // Exactly a "<Server> <Location>" pair split on the first whitespace.
    let (server, location) = trimmed.split_once(char::is_whitespace)?;
    let server = server.trim();
    let location = location.trim();
    // The server token is always a bare alphanumeric word (server names carry no
    // spaces or punctuation); reject anything else so ordinary chat that happens
    // to mention a realm can't be mistaken for a `/server` reply.
    if server.is_empty() || !server.chars().all(|c| c.is_ascii_alphanumeric()) {
        return None;
    }
    // Current client replies wrap the location in a localized JSON key:
    // `{"k":"NexusPortal.Horizon"}`. Use the key value as the location.
    let location: String = if location.starts_with('{') {
        let value: serde_json::Value = serde_json::from_str(location).ok()?;
        value.get("k")?.as_str()?.trim().to_string()
    } else {
        location.to_string()
    };
    let location = location.trim();
    if location == "Nexus" {
        Some((server.to_string(), None))
    } else if let Some(realm) = location.strip_prefix("NexusPortal.") {
        let realm = realm.trim();
        if realm.is_empty() {
            None
        } else {
            Some((server.to_string(), Some(realm.to_string())))
        }
    } else if let Some(canonical_server) =
        realmhound_core::protocol::servers::canonical_server_name(server)
    {
        // Plain "<Server> <Realm>" form: require a single capitalized
        // alphanumeric realm token and a known server so ordinary lines such as
        // "EUWest is popping right now" or "Hello there" are still ignored.
        let plain_realm = location
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_uppercase())
            && location.chars().all(|c| c.is_ascii_alphanumeric());
        plain_realm.then(|| (canonical_server.to_string(), Some(location.to_string())))
    } else {
        None
    }
}

/// Recognize a `/server` reply from a full text packet, returning
/// `(server, optional_realm)`. Requires a system-message sender: server
/// announcements carry a negative object id (or empty sender) and no recipient,
/// whereas player whisper/party/guild chat has a recipient or `#`-prefixed name
/// and public chat has a non-negative object id. Gating this way means ordinary
/// chat that happens to read like `<Server> Nexus` can never spoof the header.
pub(crate) fn parse_server_command_packet(
    packet: &realmhound_core::protocol::TextPacket,
) -> Option<(String, Option<String>)> {
    let parsed =
        parse_server_command(&packet.text).or_else(|| parse_server_command(&packet.clean_text))?;
    let system_sender = packet.object_id < 0
        || packet.name.is_empty()
        || packet.name.eq_ignore_ascii_case("Server")
        || packet.name.eq_ignore_ascii_case("#Server");
    let is_system = packet.recipient.is_empty() && system_sender;
    is_system.then_some(parsed)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WarningSeverity {
    Orange,
    Red,
}

#[derive(Debug, Clone)]
pub struct WarningEntry {
    pub timestamp: DateTime<Local>,
    pub text: String,
    pub severity: WarningSeverity,
    pub copyable: bool,
}

impl WarningEntry {
    pub fn new(text: String, severity: WarningSeverity, copyable: bool) -> Self {
        Self {
            timestamp: Local::now(),
            text,
            severity,
            copyable,
        }
    }
}

/// Result of a DM entry interaction.
enum DmAction {
    /// No interaction.
    None,
    /// Left-click: copy `/t name` to clipboard.
    CopyReply(String),
    /// Right-click menu: navigate to Chat with this sender.
    ViewChat(String),
}

/// Dungeon-entered entry data.
#[derive(Debug, Clone)]
pub struct DungeonEntry {
    /// Timestamp when the dungeon was entered
    pub timestamp: DateTime<Local>,
    /// Monotonic expiry time for the join countdown (immune to wall-clock
    /// changes). Anchored to the observed portal spawn (or entry time as a
    /// fallback) plus [`DUNGEON_JOIN_WINDOW`]. Set to "now" to force-expire when
    /// the player leaves this map.
    pub expires_at: std::time::Instant,
    /// Display name of the dungeon
    pub dungeon_name: String,
    /// Portal object id for sprite rendering (None if unknown)
    pub portal_id: Option<i32>,
    /// Per-modifier display chips (name + type + danger color) for the Live Feed
    /// second line, in callout order.
    pub mods: Vec<ModChip>,
    /// Outline / background fill category for the whole callout.
    pub outline: OutlineKind,
    /// Dungeon grade (e.g. "S", "A"), if present
    pub grade: Option<String>,
    /// Total loot bonus (%) summed across the modifiers (0 if none).
    pub loot_bonus: i32,
    /// Total dust bonus (%) summed across the modifiers (0 if none).
    pub dust_bonus: i32,
    /// Total XP bonus (%) summed across the modifiers (0 if none).
    pub xp_bonus: i32,
    /// Clipboard callout for this dungeon entry, e.g.
    /// `snake 15lb synd j`. `None` for non-callable dungeons (Crystal Cavern,
    /// Cultist Hideout, The Void) and for Dimitus dungeons only when the
    /// "Disable Dimitus clipboard callouts" setting is enabled. Dungeons without
    /// a curated nickname fall back to their lowercased full name.
    pub callout: Option<String>,
    /// Whether this dungeon carries the Dimitus modifier (gets its own icon).
    pub is_dimitus: bool,
    /// Raw modifier tokens retained for callout recomputation when settings change.
    pub modifier_tokens: Vec<String>,
    /// Server name at time of dungeon entry (for callout assembly).
    pub server_name: Option<String>,
    /// Realm name at time of dungeon entry (for callout assembly).
    pub realm_name: Option<String>,
    /// Realm completion (percent) of the realm this dungeon was entered from,
    /// when it was entered through a realm portal and the realm is still the one
    /// we are tracking. Drives the optional realm-status callout suffix.
    pub realm_score_percent: Option<i32>,
    /// True when this dungeon was entered from a hub space counted as the Nexus
    /// (its portal was used there -- key or spawn we saw -- or the party call out
    /// of one), or later found hosted on the hub server. Drives the optional
    /// `Opened in Nexus` suffix, in both cases on recomputation.
    pub entered_from_nexus: bool,
    /// True when the join window is estimated rather than anchored to an observed
    /// portal spawn (e.g. joined via a party call). Estimated entries use a
    /// shorter window and mark the countdown with a `?`.
    pub estimated: bool,
    /// Map seed (fp) of the instance, used to match the CombatManager's per-run
    /// timer freeze to this row.
    pub map_seed: i32,
    /// Monotonic entry time, driving the live "time in dungeon" run timer.
    pub entered_at: std::time::Instant,
    /// Committed per-run elapsed (ms) once the run has ended; `None` while the
    /// run is still in progress and the timer ticks live.
    pub frozen_elapsed_ms: Option<i64>,
}

/// Join window for entries with an observed portal spawn anchor.
const DUNGEON_WINDOW_ANCHORED: std::time::Duration = DUNGEON_JOIN_WINDOW;
/// Shorter join window for estimated (party-call) entries: the portal spawned
/// before we joined, so trim 5s to better reflect the real joinable time.
const DUNGEON_WINDOW_ESTIMATED: std::time::Duration = std::time::Duration::from_secs(25);

/// Time from a realm-close message to the castle teleport.
pub(crate) const CASTLE_TELEPORT_WINDOW: std::time::Duration = std::time::Duration::from_secs(120);

/// How long after entering a dungeon the connection to its instance still counts
/// as that instance's host. The host is identified from the new socket a beat
/// after the dungeon's MapInfo arrives, so the hint is always slightly late.
pub(crate) const NEXUS_ORIGIN_WINDOW: std::time::Duration = std::time::Duration::from_secs(10);

/// How many recent entries of one dungeon the panel remembers, and therefore the
/// widest window `learn_event_mods_runs` can compare. An event that started
/// mid-session is recognized a few runs in, so a handful of spawns is enough.
const MAX_LEARN_EVENT_MOD_SETS: usize = 10;

/// How long a learned event-mod tag stays removed from callouts without
/// contradicting dungeon data (two weeks).
pub const EVENT_MOD_TAG_MAX_AGE: std::time::Duration =
    std::time::Duration::from_secs(14 * 24 * 60 * 60);

/// A modifier identified as applied by an event to a dungeon, with the wall-clock
/// time it was removed from callouts (used for the two-week expiry).
#[derive(Debug, Clone)]
pub struct EventModTag {
    pub token: String,
    pub removed_at: std::time::SystemTime,
}

/// Active learned event-mod tags per dungeon.
pub type EventModTagsByDungeon = std::collections::HashMap<String, Vec<EventModTag>>;

fn event_mod_tag_expired(tag: &EventModTag, now: std::time::SystemTime) -> bool {
    now.duration_since(tag.removed_at)
        .is_ok_and(|age| age > EVENT_MOD_TAG_MAX_AGE)
}

/// Convert an `Instant` (used by feed-entry clocks and tests) to the wall-clock
/// `SystemTime` scale used for event-mod tag expiry.
fn system_time_from_instant(instant: std::time::Instant) -> std::time::SystemTime {
    let now_instant = std::time::Instant::now();
    let now_wall = std::time::SystemTime::now();
    if let Some(ahead) = instant.checked_duration_since(now_instant) {
        now_wall + ahead
    } else {
        now_wall
            .checked_sub(now_instant.saturating_duration_since(instant))
            .unwrap_or(now_wall)
    }
}

/// Whether two modifier tokens name the same mod (wire ids vary by separators).
fn same_modifier(a: &str, b: &str) -> bool {
    realmhound_core::dungeon_modifiers::canonical(a)
        == realmhound_core::dungeon_modifiers::canonical(b)
}

/// Add a dungeon entry's modifier set to the learned history.
pub(crate) fn remember_dungeon_mods(
    sets_by_dungeon: &mut std::collections::HashMap<String, Vec<Vec<String>>>,
    dungeon: &str,
    modifier_tokens: &[String],
) {
    let sets = sets_by_dungeon.entry(dungeon.to_string()).or_default();
    sets.push(modifier_tokens.to_vec());
    if sets.len() > MAX_LEARN_EVENT_MOD_SETS {
        let overflow = sets.len() - MAX_LEARN_EVENT_MOD_SETS;
        sets.drain(0..overflow);
    }
}

/// Mods the session has recognized as applied by an event to every instance of
/// `dungeon`. Shared by the panel callout and the worker's automatic callout.
pub(crate) fn select_learned_mods(
    enabled: bool,
    runs: usize,
    sets_by_dungeon: &std::collections::HashMap<String, Vec<Vec<String>>>,
    dungeon: &str,
) -> Vec<String> {
    if !enabled {
        return Vec::new();
    }
    let Some(sets) = sets_by_dungeon.get(dungeon) else {
        return Vec::new();
    };
    if sets.len() < runs || runs == 0 {
        return Vec::new();
    }
    let recent = &sets[sets.len() - runs..];
    let mut candidates = recent[0].clone();
    candidates.retain(|modifier| {
        recent[1..]
            .iter()
            .all(|set| set.iter().any(|t| same_modifier(t, modifier)))
    });
    // A mod that stood alone in at least one of those entries cannot be part of
    // the rolled set (which fills the instance's grade), so it is one the game
    // added. Requiring this keeps three identical *rolls* from suppressing a
    // genuine call.
    candidates.retain(|modifier| {
        recent
            .iter()
            .any(|set| set.len() == 1 && same_modifier(&set[0], modifier))
    });
    candidates
}

/// Learn and expire the event-mod tags for one new dungeon instance.
///
/// Active tags are returned to normal callouts when this instance spawns
/// without a previously identified guaranteed mod (the event ended), or once
/// they are older than [`EVENT_MOD_TAG_MAX_AGE`]. On expiry the learning
/// history is cleared too, so stale event runs cannot immediately re-tag the
/// same mod.
pub(crate) fn remember_dungeon_mods_tracked(
    sets_by_dungeon: &mut std::collections::HashMap<String, Vec<Vec<String>>>,
    tags_by_dungeon: &mut EventModTagsByDungeon,
    dungeon: &str,
    modifier_tokens: &[String],
    now: std::time::SystemTime,
    learn_enabled: bool,
    runs: usize,
) {
    let skip_learning;
    {
        let tags = tags_by_dungeon.entry(dungeon.to_string()).or_default();
        let before = tags.len();
        tags.retain(|tag| !event_mod_tag_expired(tag, now));
        let expired = tags.len() != before;
        if expired {
            tags.clear();
            if let Some(sets) = sets_by_dungeon.get_mut(dungeon) {
                sets.clear();
            }
        }
        let ended = tags.iter().any(|tag| {
            !modifier_tokens
                .iter()
                .any(|token| same_modifier(token, &tag.token))
        });
        if ended {
            tags.clear();
            if let Some(sets) = sets_by_dungeon.get_mut(dungeon) {
                sets.clear();
            }
        }
        skip_learning = expired || ended;
    }
    remember_dungeon_mods(sets_by_dungeon, dungeon, modifier_tokens);
    if learn_enabled && !skip_learning {
        let learned = select_learned_mods(true, runs.max(1), sets_by_dungeon, dungeon);
        if !learned.is_empty() {
            let tags = tags_by_dungeon.entry(dungeon.to_string()).or_default();
            for token in learned {
                if !tags.iter().any(|tag| same_modifier(&tag.token, &token)) {
                    tags.push(EventModTag {
                        token,
                        removed_at: now,
                    });
                }
            }
        }
    }
    if tags_by_dungeon.get(dungeon).is_some_and(Vec::is_empty) {
        tags_by_dungeon.remove(dungeon);
    }
}

/// The event mods currently removed from callouts for `dungeon` under the
/// current learning settings.
///
/// A stored tag entry keeps its active tokens filtered to what the current
/// `runs` window recognizes; an expired entry returns nothing rather than
/// falling back to stale learning history. When no entry exists, the current
/// history is evaluated directly (e.g. after re-enabling the feature).
pub(crate) fn effective_event_mods(
    sets_by_dungeon: &std::collections::HashMap<String, Vec<Vec<String>>>,
    tags_by_dungeon: &EventModTagsByDungeon,
    dungeon: &str,
    enabled: bool,
    runs: usize,
    now: std::time::SystemTime,
) -> Vec<String> {
    if !enabled {
        return Vec::new();
    }
    let learned = select_learned_mods(true, runs.max(1), sets_by_dungeon, dungeon);
    let Some(tags) = tags_by_dungeon.get(dungeon) else {
        return learned;
    };
    if tags.iter().any(|tag| event_mod_tag_expired(tag, now)) {
        return Vec::new();
    }
    tags.iter()
        .filter(|tag| {
            learned
                .iter()
                .any(|modifier| same_modifier(modifier, &tag.token))
        })
        .map(|tag| tag.token.clone())
        .collect()
}

/// Recompute every dungeon's active event-mod tags after a learning-setting
/// change (e.g. a new `learn_event_mods_runs` window), preserving timestamps of
/// tags that remain active.
pub(crate) fn reconcile_event_mod_tags(
    sets_by_dungeon: &mut std::collections::HashMap<String, Vec<Vec<String>>>,
    tags_by_dungeon: &mut EventModTagsByDungeon,
    now: std::time::SystemTime,
    learn_enabled: bool,
    runs: usize,
) {
    let dungeons: std::collections::HashSet<String> = sets_by_dungeon
        .keys()
        .chain(tags_by_dungeon.keys())
        .cloned()
        .collect();
    for dungeon in dungeons {
        let expired = tags_by_dungeon
            .get(&dungeon)
            .is_some_and(|tags| tags.iter().any(|tag| event_mod_tag_expired(tag, now)));
        if expired {
            tags_by_dungeon.remove(&dungeon);
            if let Some(sets) = sets_by_dungeon.get_mut(&dungeon) {
                sets.clear();
            }
            continue;
        }
        if !learn_enabled {
            tags_by_dungeon.remove(&dungeon);
            continue;
        }
        let learned = select_learned_mods(true, runs.max(1), sets_by_dungeon, &dungeon);
        if learned.is_empty() {
            tags_by_dungeon.remove(&dungeon);
            continue;
        }
        let existing = tags_by_dungeon.remove(&dungeon).unwrap_or_default();
        let mut next = Vec::with_capacity(learned.len());
        for token in learned {
            if let Some(tag) = existing
                .iter()
                .find(|tag| same_modifier(&tag.token, &token))
            {
                next.push(tag.clone());
            } else {
                next.push(EventModTag {
                    token,
                    removed_at: now,
                });
            }
        }
        tags_by_dungeon.insert(dungeon, next);
    }
}

/// Whether a MapInfo map name is a hub space whose portals are Nexus portals:
/// the Nexus itself plus the Vault, Guild Hall and Bazaar.
///
/// The game counts all of these as the Nexus -- `/server` answers `Nexus` from
/// inside them and a dungeon entered from one returns the player to the Nexus --
/// so a portal used in any of them is a Nexus portal. Names arrive as
/// localization tokens (`{s.nexus}`, `{s.vault}`, `{s.guildhall}`) or resolved
/// (`Nexus`, `Guild Hall`), so the match is on the raw name either way.
///
/// Realm entries reached from a hub are not hub maps: they report their own
/// names (Meridian, Hearth, ...) plus a realm score, so a realm portal used in
/// the Nexus never produces a Nexus marker.
pub(crate) fn is_hub_map(display_name: &str) -> bool {
    const HUB_MARKERS: &[&str] = &["nexus", "vault", "guildhall", "guild hall", "bazaar"];
    let name = display_name.trim().to_ascii_lowercase();
    HUB_MARKERS.iter().any(|hub| name.contains(hub))
}

/// Whether a dungeon's `MapInfo` realm field names a hub space rather than a
/// realm, i.e. the dungeon was opened in a hub (the Nexus, or the Vault, Guild
/// Hall and Bazaar, which all count as the Nexus).
///
/// The field names the area a dungeon was opened in: hubs report the plain Nexus
/// (`Nexus`, or `{s.nexus}` in the raw form), while a realm entry reports
/// `NexusPortal.<Realm>` and a dungeon opened in a realm reports that same realm
/// name. So a hub parent is the plain Nexus, never the `NexusPortal.` prefix that
/// marks a realm (see [`parse_realm_name_for_realm`]).
pub(crate) fn realm_field_is_hub(realm_name_field: &str) -> bool {
    let name = realm_name_field
        .trim()
        .trim_start_matches("{s.")
        .trim_end_matches('}')
        .trim()
        .to_ascii_lowercase();
    name.is_empty()
        || matches!(
            name.as_str(),
            "nexus"
                | "nexusportal"
                | "nexusportal."
                | "vault"
                | "guildhall"
                | "guild hall"
                | "bazaar"
        )
}

impl DungeonEntry {
    /// Create a new dungeon entry from a display name and decoded modifier tokens.
    ///
    /// Modifier display names and reward bonuses are resolved from locally
    /// extracted game assets; unknown tokens are prettified and contribute 0.
    pub fn new(
        dungeon_name: String,
        portal_id: Option<i32>,
        modifier_tokens: &[String],
        grade: Option<String>,
        params: &crate::panels::dungeon_callout::DungeonCalloutParams<'_>,
        server_name: Option<String>,
        realm_name: Option<String>,
        realm_score_percent: Option<i32>,
        anchor: std::time::Instant,
        estimated: bool,
    ) -> Self {
        let mods: Vec<ModChip> = modifier_chips::chips_from_tokens(modifier_tokens);
        let outline = realmhound_core::dungeon_modifiers::outline_kind(modifier_tokens);
        let bonus = realmhound_core::dungeon_modifiers::total_bonus(modifier_tokens);
        let is_dimitus =
            realmhound_core::dungeon_modifiers::contains_modifier(modifier_tokens, "DIMITUS");
        // Build the clipboard callout from the dungeon's short nickname (or the
        // lowercased full name as a fallback) plus modifier-derived tags.
        // Returns None for non-callable dungeons and, when Dimitus is disabled
        // in the reward-mod list, Dimitus dungeons.
        let callout = crate::panels::dungeon_callout::dungeon_callout_for(
            &dungeon_name,
            modifier_tokens,
            params,
        );
        // Non-callable dungeons (Crystal Cavern, Cultist Hideout, The Void) can't
        // be joined from the outside, so they start expired with no timer.
        let window = if estimated {
            DUNGEON_WINDOW_ESTIMATED
        } else {
            DUNGEON_WINDOW_ANCHORED
        };
        let expires_at = if crate::panels::dungeon_callout::is_non_callable(&dungeon_name) {
            std::time::Instant::now()
        } else {
            anchor + window
        };
        Self {
            timestamp: Local::now(),
            expires_at,
            dungeon_name,
            portal_id,
            mods,
            outline,
            grade,
            loot_bonus: bonus.loot,
            dust_bonus: bonus.dust,
            xp_bonus: bonus.xp,
            callout,
            is_dimitus,
            modifier_tokens: modifier_tokens.to_vec(),
            server_name,
            realm_name,
            realm_score_percent,
            entered_from_nexus: false,
            estimated,
            map_seed: 0,
            entered_at: std::time::Instant::now(),
            frozen_elapsed_ms: None,
        }
    }

    /// The nominal join window length for this entry, used as the countdown
    /// fraction denominator so the circle starts full.
    pub fn window(&self) -> std::time::Duration {
        if self.estimated {
            DUNGEON_WINDOW_ESTIMATED
        } else {
            DUNGEON_WINDOW_ANCHORED
        }
    }

    /// Remaining join window as of `now`, saturating at zero once the window
    /// elapses. Drives the countdown circle and the expired styling.
    pub fn remaining(&self, now: std::time::Instant) -> std::time::Duration {
        self.expires_at.saturating_duration_since(now)
    }

    /// Force this entry into the expired state (e.g. when the player leaves the
    /// map and can no longer call the dungeon they were in).
    pub fn deactivate(&mut self) {
        self.expires_at = std::time::Instant::now();
    }

    /// Elapsed time for the dungeon run timer: the frozen committed value once
    /// the run has ended, else the live time since entry.
    pub fn run_elapsed(&self, now: std::time::Instant) -> std::time::Duration {
        match self.frozen_elapsed_ms {
            Some(ms) => std::time::Duration::from_millis(ms.max(0) as u64),
            None => now.saturating_duration_since(self.entered_at),
        }
    }
}

/// Format a dungeon run duration as `M:SS` (or `H:MM:SS` past an hour).
fn format_run_timer(d: std::time::Duration) -> String {
    let total = d.as_secs();
    let h = total / 3600;
    let m = (total % 3600) / 60;
    let s = total % 60;
    if h > 0 {
        format!("{}:{:02}:{:02}", h, m, s)
    } else {
        format!("{}:{:02}", m, s)
    }
}

/// Format a raw map display name for the feed.
///
/// First resolves known localization keys via the dungeon portal map. If the
/// name is still an unresolved localization key (e.g. "{s.spider_den}"), strips
/// the `{s.` / `}` wrapper and title-cases the words so it renders cleanly.
pub(crate) fn format_dungeon_name(raw: &str) -> String {
    let normalized = get_dungeon_portal_map().normalize_dungeon_name(raw);

    let trimmed = normalized.trim();
    if let Some(inner) = trimmed
        .strip_prefix("{s.")
        .and_then(|s| s.strip_suffix('}'))
    {
        return title_case_words(&inner.replace('_', " "));
    }

    normalized
}

/// Title-case each whitespace-separated word in `input`.
fn title_case_words(input: &str) -> String {
    input
        .split_whitespace()
        .map(|word| {
            let mut chars = word.chars();
            match chars.next() {
                Some(first) => {
                    first.to_uppercase().collect::<String>() + &chars.as_str().to_lowercase()
                }
                None => String::new(),
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Active encounter data (realm boss/event visible in range).
#[derive(Debug, Clone)]
pub struct ActiveEncounter {
    /// Object type ID (for sprite rendering)
    pub object_type: u16,
    /// Display name
    pub name: String,
    /// When this encounter was first seen (for ordering - newest first)
    pub added_at: std::time::Instant,
}

/// Live feed panel state and UI.
/// Filter signature for [`FeedLayoutCache`]. Any change invalidates the
/// cached visible-entry list.
#[derive(PartialEq)]
struct FeedFilterKey {
    entries_rev: u64,
    loot_filters: LootFilters,
    prop_filters: PropertyFilters,
    show_loot_drops: bool,
    show_dms: bool,
    show_dms_filter: bool,
    show_who_roster: bool,
    show_dungeon_entries: bool,
    show_boss_calls: bool,
    show_realm_warnings: bool,
    show_dust_full: bool,
    show_exaltations: bool,
}

/// Cached filtered indices + per-row heights for `ScrollArea::show_viewport`
/// virtualization in `LiveFeedPanel`.
struct FeedLayoutCache {
    key: FeedFilterKey,
    visible_indices: Vec<usize>,
    row_heights: Vec<f32>,
}

pub struct LiveFeedPanel {
    /// Feed entries (newest at front)
    entries: VecDeque<FeedEntry>,
    /// Whether to auto-scroll to newest entries
    auto_scroll: bool,
    /// Whether we need to scroll to top on the next frame (set when new entry added)
    needs_scroll_to_top: bool,
    /// Status message for user feedback
    status_message: Option<(String, std::time::Instant)>,
    /// True until a map load (HELLO) is captured this session. While set, the app
    /// launched mid-map and capture only begins on the next map change.
    awaiting_first_map: bool,
    /// Latches once the main account has been Connected at least once this
    /// session. Prevents the mid-game capture hint from re-flashing during the
    /// brief disconnects that occur on every portal / map change.
    has_captured_connection: bool,
    /// Active encounters (realm bosses/events currently in view)
    /// Key is object_id (instance ID)
    active_encounters: HashMap<i32, ActiveEncounter>,
    /// Highest recovered Live Feed event id from the worker window.
    recovered_event_seq: u64,
    /// Bumps whenever `entries` changes structurally (push/clear/dismiss/mod update).
    entries_rev: u64,
    /// Monotonic entry ids parallel to `entries`, used to preserve measured row
    /// heights across `push_entry` / eviction without scroll jitter.
    entry_ids: VecDeque<u64>,
    next_entry_id: u64,
    measured_heights: HashMap<u64, f32>,
    /// Last `available_width` (rounded to whole px) used to measure row heights.
    measured_width_px: i32,
    /// Cached filtered indices & measured row heights so `entry_passes_filter`
    /// (which locks `AssetManager`) is not re-evaluated 2-3x per frame and
    /// off-screen feed cards are skipped via `ScrollArea::show_viewport`.
    layout_cache: Option<FeedLayoutCache>,
    /// Whether older entries were trimmed from the displayed window.
    trimmed_history: bool,
    /// Original time of the event currently being recovered.
    event_time: Option<DateTime<Local>>,
    /// Same event as an `Instant`, for deadlines and countdowns.
    event_instant: Option<std::time::Instant>,
    /// True once the worker has published the learned modifier sets.
    learned_from_worker: bool,
    /// Timer freezes that arrived before their dungeon row (keyed by map seed).
    pending_freezes: HashMap<i32, i64>,

    // === Realm Status Bar State ===
    /// Current server name (e.g., "EUWest")
    server_name: Option<String>,
    /// Current realm name (e.g., "Medusa") - remembered when entering dungeons
    realm_name: Option<String>,
    /// Current map/location display name (e.g., "Spider Den", "Nexus")
    location_name: String,
    /// Realm score: (current_score, max_score) - None if not in realm
    realm_score: Option<(i32, i32)>,
    /// True when showing remembered score from before entering dungeon
    is_score_stale: bool,
    /// True when the player is inside a dungeon (from MapChanged.is_dungeon).
    currently_in_dungeon: bool,
    /// Whether the map this dungeon entry replaced was itself a dungeon (set
    /// alongside [`Self::currently_in_dungeon`]). A dungeon keyed open inside
    /// another instance runs on that instance's host, which for a hub-opened
    /// parent is the hub: the host hint alone would then call the child a Nexus
    /// entry, so it only counts for entries that came from outside a dungeon.
    left_from_dungeon: bool,
    /// Whether the map the player is standing on is a realm (MapInfo reported a
    /// realm score). Set by [`Self::update_location`].
    map_is_realm: bool,
    /// Whether the map this location update replaced was a realm. A dungeon call
    /// only names the realm score when its portal was opened in a realm, so a
    /// dungeon keyed open in the Nexus, inside another dungeon or in the Oryx
    /// areas (Castle / Chamber / Wine Cellar / Sanctuary) inherits nothing even
    /// though the realm score stays remembered there. Captured by
    /// [`Self::update_location`] and read by [`Self::push_dungeon`].
    left_from_realm: bool,
    /// Whether the map the player is standing on is a hub space (the Nexus, the
    /// Vault, the Guild Hall, the Bazaar -- see [`is_hub_map`]). A dungeon opened
    /// there (a portal or a key) is what [`Self::opened_in_nexus`] names; realm
    /// entries reached from a hub keep their own map names (Meridian, Hearth,
    /// ...) and are never Nexus entries. Set by [`Self::update_location`].
    map_is_hub: bool,
    /// Whether the map this location update replaced was a hub space. Only an
    /// immediately preceding hub counts, so a dungeon entered from a realm (or
    /// from another dungeon) is never labelled `in nex`. Captured by
    /// [`Self::update_location`] and read by [`Self::push_dungeon`].
    left_from_hub: bool,
    /// When the hub host was last named (see [`Self::set_server_name`]), for as
    /// long as it has not been claimed by a dungeon entry. The client connects to
    /// an instance's host *before* that instance's MapInfo arrives, so a
    /// party-call join names the host first: the hint has to be kept until the
    /// entry it belongs to shows up (see [`Self::push_dungeon`]) rather than only
    /// read when the entry already exists.
    hub_host_hint: Option<std::time::Instant>,
    /// Whether the map the player just entered is a dungeon that names no realm
    /// of its own, entered from a realm. A dungeon's MapInfo carries the area it
    /// was opened in ("NexusPortal.<Realm>" from a realm portal), so a dungeon
    /// that names none while we were in a realm is not part of that realm: it
    /// runs under the Nexus, which is what a party call into someone else's
    /// Nexus-popped key looks like. Set by [`Self::update_location`], read (and
    /// spent) by [`Self::push_dungeon`].
    nexus_parent_dungeon: bool,
    /// Countdown expiry to the castle teleport after a realm close.
    /// `None` when no realm-close countdown is active. Cleared on a fresh realm
    /// entry, hub entry, or disconnect; kept running while diving into a
    /// dungeon from the closing realm.
    castle_timer_expires_at: Option<std::time::Instant>,
    /// True once the realm has closed and the Oryx endgame (Castle/Chamber/Wine
    /// Cellar/Sanctuary) sequence has begun. While set, dungeons
    /// opened with a key inside the castle areas stay callable even though the
    /// stale realm score still reads 100% (CLOSED). Reset alongside
    /// `castle_timer_expires_at` when the realm context genuinely ends (a fresh
    /// realm, a hub, or disconnect).
    realm_closed: bool,

    // === Dust Status Bar State ===
    /// Cached dust amounts for both seasonal and regular accounts.
    dust_state: DustState,
    /// Whether current character is seasonal (for dust display emphasis).
    is_seasonal: bool,
    /// How the forge-dust readout lays out the two accounts (mirrors
    /// `LiveFeedSettings::dust_display_mode`).
    dust_display_mode: realmhound_core::settings::DustDisplayMode,
    /// How the forge-materials readout lays out the two accounts (mirrors
    /// `LiveFeedSettings::materials_display_mode`).
    materials_display_mode: realmhound_core::settings::MaterialsDisplayMode,
    /// Signature (fp, name, modifiers, grade) of the most recently pushed dungeon
    /// entry. Suppresses duplicate dungeon entries on repeated MapInfo packets;
    /// cleared when leaving the dungeon (entering a hub/realm). The `fp` (map
    /// seed) distinguishes separate instances of the same dungeon type.
    last_dungeon_signature: Option<(i32, String, Vec<String>, Option<String>)>,
    /// Prefix clipboard callouts with `/p`. Mirrors
    /// `Settings.live_feed.call_for_party`. Toggled from the tab header.
    call_for_party: bool,
    /// Prefix clipboard callouts with the short server name.
    /// Mirrors `Settings.live_feed.include_server_name`. Toggled from the header.
    include_server_name: bool,
    /// Mirrors `Settings.live_feed.include_realm_name`. Toggled from the header.
    include_realm_name: bool,
    /// Where the join marker `j` is placed in dungeon callouts.
    /// Mirrors `Settings.live_feed.dungeon_join_position`.
    dungeon_join_position: realmhound_core::settings::JoinPosition,
    /// Where the join marker `j` is placed in event callouts.
    /// Mirrors `Settings.live_feed.event_join_position`.
    event_join_position: realmhound_core::settings::JoinPosition,
    /// Whether dungeon callouts use short nicknames or full names.
    /// Mirrors `Settings.live_feed.dungeon_name_style`.
    dungeon_name_style: realmhound_core::settings::DungeonNameStyle,
    /// Whether event callouts use short names or full names.
    /// Mirrors `Settings.live_feed.event_name_style`.
    event_name_style: realmhound_core::settings::DungeonNameStyle,
    /// Whether event callouts append the upcoming-dungeon hint.
    /// Mirrors `Settings.live_feed.event_add_upcoming`.
    event_add_upcoming: bool,
    /// How the loot-boost tag is rendered. Mirrors `Settings.live_feed.loot_label`.
    loot_label: realmhound_core::settings::LootLabel,
    /// How the dust-boost tag is rendered. Mirrors `Settings.live_feed.dust_label`.
    dust_label: realmhound_core::settings::DustLabel,
    /// How the XP-boost tag is rendered. Mirrors `Settings.live_feed.xp_label`.
    xp_label: realmhound_core::settings::XpLabel,
    /// Minimum loot bonus (%) for the loot tag. Mirrors
    /// `Settings.live_feed.loot_threshold`.
    loot_threshold: i32,
    /// Minimum dust bonus (%) for the dust tag. Mirrors
    /// `Settings.live_feed.dust_threshold`.
    dust_threshold: i32,
    /// Minimum XP bonus (%) for the XP tag. Mirrors
    /// `Settings.live_feed.xp_threshold`.
    xp_threshold: i32,
    /// Whether to call mods the game applies to an instance itself during a
    /// special event. Mirrors `Settings.live_feed.call_event_mods`.
    call_event_mods: bool,
    /// Whether to recognize event mods from the dungeons the user enters.
    /// Mirrors `Settings.live_feed.learn_event_mods`.
    learn_event_mods: bool,
    /// How many consecutive spawns of one dungeon must carry a mod before it is
    /// recognized as an event mod. Mirrors
    /// `Settings.live_feed.learn_event_mods_runs`.
    learn_event_mods_runs: u32,
    /// Modifier sets of this session's dungeon entries, keyed by the dungeon's
    /// display name, newest last (capped). Used to recognize the mods the game
    /// applies to every instance of a dungeon during an event, which the game
    /// files cannot mark (see `EVENT_PRESET_MODS`).
    dungeon_mod_sets: HashMap<String, Vec<Vec<String>>>,
    /// Learned event-mod tags currently removed from callouts, keyed by the
    /// dungeon's display name with the time each was removed.
    dungeon_event_tags: EventModTagsByDungeon,
    /// How the realm a dungeon was entered from is named. Mirrors
    /// `Settings.live_feed.realm_status`.
    realm_status: realmhound_core::settings::RealmStatusMode,
    /// Minimum realm score (%) for the `in <n>% realm` tag. Mirrors
    /// `Settings.live_feed.realm_status_threshold`.
    realm_status_threshold: i32,
    /// The Nexus marker a dungeon opened in a hub space gets appended (`nex` or
    /// `in nexus`; nothing when unset). Mirrors
    /// `Settings.live_feed.nexus_marker`.
    nexus_marker: realmhound_core::settings::NexusMarker,
    /// Whether callout reward values include a `%` sign.
    /// Mirrors `Settings.live_feed.callout_percent`.
    callout_percent: bool,
    /// Editable reward-modifier callout tags. Mirrors `Settings.live_feed.reward_mods`.
    reward_mods: Vec<realmhound_core::settings::RewardModEntry>,
    /// Dungeon short-name overrides. Mirrors `Settings.live_feed.dungeon_name_overrides`.
    dungeon_name_overrides: std::collections::BTreeMap<String, String>,
    /// Event short-name overrides. Mirrors `Settings.live_feed.event_name_overrides`.
    event_name_overrides: std::collections::BTreeMap<String, String>,
    /// Emote object ids owned by the account, shared from `AccountData` each
    /// frame. Used to decide whether `:code:` emote tags in callout previews
    /// render as sprites or raw code with a warning.
    owned_wardrobe_ids: std::sync::Arc<Vec<i32>>,
    /// Alien Invasion callout prefixes / options. Mirror the matching
    /// `Settings.live_feed.alien_*` fields.
    alien_adept_prefix: String,
    alien_veteran_prefix: String,
    alien_wave4_boss: bool,
    /// Set when a header toggle changes so the app can persist it.
    pending_header_settings_save: bool,
    /// Observed portal spawn times keyed by portal object id. Populated from
    /// `UpdateReceived` new-objects classified as portals, pruned on drops and
    /// cleared on map change. Used to anchor the dungeon join countdown to the
    /// real spawn instead of the local entry time.
    portal_spawns: HashMap<i32, std::time::Instant>,
    /// Spawn instant of the portal the player just used (from the outgoing
    /// UsePortal packet), consumed by the next `push_dungeon` to anchor its
    /// countdown. `None` falls back to the entry time.
    pending_portal_spawn: Option<std::time::Instant>,
    /// Bag-type filters that hide matching loot from the feed display. Tracking
    /// is unaffected. Independent from the Loot History filters, persisted via
    /// `LiveFeedSettings::filters`.
    loot_filters: LootFilters,
    /// Item-property (UT/ST/Shiny + rarity) display filters for the feed.
    prop_filters: PropertyFilters,
    /// Set when a filter-bar toggle changes so the app can persist it.
    pending_filter_settings_save: bool,
    /// Whether DM entries are shown in the feed (mirrors `LiveFeedSettings::show_dm_in_live_feed`).
    show_dms: bool,
    /// Whether to show DMs in the filter (mirrors `LiveFeedFilterSettings::show_dms`).
    show_dms_filter: bool,
    /// Whether `/who` roster entries are shown (mirrors `LiveFeedSettings::show_who_roster`).
    show_who_roster: bool,
    /// Whether public key-pop entries are shown (mirrors `LiveFeedSettings::show_key_pops`).
    show_key_pops: bool,
    /// Whether area-unlock entries are shown (mirrors `LiveFeedSettings::show_area_unlocks`).
    show_area_unlocks: bool,
    /// Custom key-pop "thank you" template. Mirrors
    /// `LiveFeedSettings::key_pop_thanks`.
    key_pop_thanks: String,
    /// Custom Wine Cellar Incantation "thank you" template. Mirrors
    /// `LiveFeedSettings::area_unlock_inc_thanks`.
    area_unlock_inc_thanks: String,
    /// Custom Vial of Pure Darkness "thank you" template. Mirrors
    /// `LiveFeedSettings::area_unlock_vial_thanks`.
    area_unlock_vial_thanks: String,
    /// Custom Lost Halls rune "thank you" template. Mirrors
    /// `LiveFeedSettings::area_unlock_runes_thanks`.
    area_unlock_runes_thanks: String,
    /// Whether dungeon-entry callouts are shown (mirrors `LiveFeedSettings::show_dungeon_entries`).
    show_dungeon_entries: bool,
    /// Whether realm event / boss callouts are shown (mirrors `LiveFeedSettings::show_boss_calls`).
    show_boss_calls: bool,
    /// Whether loot-drop entries are shown (mirrors `LiveFeedSettings::show_loot_drops`).
    show_loot_drops: bool,
    /// Whether realm-close / Oryx-lag warnings are shown (mirrors `LiveFeedSettings::show_realm_warnings`).
    show_realm_warnings: bool,
    /// Whether forge-dust cap warnings are shown (mirrors `LiveFeedSettings::show_dust_full`).
    show_dust_full: bool,
    /// Whether exaltation gain notifications are shown (mirrors `LiveFeedSettings::show_exaltations`).
    show_exaltations: bool,
    /// User-configurable quick-clipboard buttons (mirrors `LiveFeedSettings::custom_clip_buttons`).
    custom_clip_buttons: Vec<realmhound_core::settings::QuickClipButton>,
    /// Set when custom clip buttons are edited and need persisting.
    pending_clip_buttons_save: bool,
    /// End-of-cycle warning toggles.
    season_warnings: realmhound_core::settings::SeasonWarningSettings,
    /// Current season display name (from shared season config).
    season_name: String,
    /// Current battlepass display name (from shared season config).
    battlepass_name: String,
    /// Parsed season reset instant (UTC), or `None` when unset/invalid.
    season_reset: Option<DateTime<Utc>>,
    /// Parsed battlepass reset instant (UTC), or `None` when unset/invalid.
    battlepass_reset: Option<DateTime<Utc>>,
    /// Pending actions to be picked up by `show()` and returned to the app.
    pending_actions: Vec<super::AppAction>,
    discovery_scope: u64,
    /// Unmatched dungeon modifier token sets already warned on this session.
    seen_unmatched_mods: HashSet<Vec<String>>,
}

impl Default for LiveFeedPanel {
    fn default() -> Self {
        Self::new()
    }
}

impl LiveFeedPanel {
    /// Create a new live feed panel.
    pub fn new() -> Self {
        Self {
            entries: VecDeque::with_capacity(MAX_FEED_ENTRIES),
            trimmed_history: false,
            event_time: None,
            event_instant: None,
            learned_from_worker: false,
            pending_freezes: HashMap::new(),
            auto_scroll: true,
            needs_scroll_to_top: false,
            status_message: None,
            awaiting_first_map: true,
            has_captured_connection: false,
            active_encounters: HashMap::new(),
            recovered_event_seq: 0,
            entries_rev: 0,
            entry_ids: VecDeque::with_capacity(MAX_FEED_ENTRIES),
            next_entry_id: 1,
            measured_heights: HashMap::new(),
            measured_width_px: 0,
            layout_cache: None,
            // Realm status bar state
            server_name: None,
            realm_name: None,
            location_name: String::new(),
            realm_score: None,
            is_score_stale: false,
            currently_in_dungeon: false,
            left_from_dungeon: false,
            map_is_realm: false,
            left_from_realm: false,
            map_is_hub: false,
            left_from_hub: false,
            hub_host_hint: None,
            nexus_parent_dungeon: false,
            castle_timer_expires_at: None,
            realm_closed: false,
            // Dust status bar state
            dust_state: DustState::new(),
            is_seasonal: false,
            dust_display_mode: realmhound_core::settings::DustDisplayMode::default(),
            materials_display_mode: realmhound_core::settings::MaterialsDisplayMode::default(),
            last_dungeon_signature: None,
            call_for_party: true,
            include_server_name: false,
            include_realm_name: false,
            dungeon_join_position: realmhound_core::settings::JoinPosition::End,
            event_join_position: realmhound_core::settings::JoinPosition::None,
            dungeon_name_style: realmhound_core::settings::DungeonNameStyle::default(),
            event_name_style: realmhound_core::settings::DungeonNameStyle::default(),
            event_add_upcoming: true,
            loot_label: realmhound_core::settings::LootLabel::default(),
            dust_label: realmhound_core::settings::DustLabel::default(),
            xp_label: realmhound_core::settings::XpLabel::default(),
            loot_threshold: 5,
            dust_threshold: 10,
            xp_threshold: 10,
            call_event_mods: true,
            learn_event_mods: true,
            learn_event_mods_runs: realmhound_core::settings::LEARN_EVENT_MOD_RUNS_DEFAULT,
            dungeon_mod_sets: HashMap::new(),
            dungeon_event_tags: HashMap::new(),
            realm_status: realmhound_core::settings::RealmStatusMode::default(),
            realm_status_threshold: 33,
            nexus_marker: realmhound_core::settings::NexusMarker::None,
            callout_percent: false,
            reward_mods: realmhound_core::settings::default_reward_mods(),
            dungeon_name_overrides: std::collections::BTreeMap::new(),
            event_name_overrides: std::collections::BTreeMap::new(),
            owned_wardrobe_ids: std::sync::Arc::new(Vec::new()),
            alien_adept_prefix: "adept wave".to_string(),
            alien_veteran_prefix: "veteran wave".to_string(),
            alien_wave4_boss: true,
            pending_header_settings_save: false,
            portal_spawns: HashMap::new(),
            pending_portal_spawn: None,
            loot_filters: LootFilters::default(),
            prop_filters: PropertyFilters::default(),
            pending_filter_settings_save: false,
            show_dms: true,
            show_dms_filter: true,
            show_who_roster: true,
            show_key_pops: true,
            show_area_unlocks: true,
            key_pop_thanks: thanks::DEFAULT_KEY_POP.to_string(),
            area_unlock_inc_thanks: thanks::DEFAULT_INC.to_string(),
            area_unlock_vial_thanks: thanks::DEFAULT_VIAL.to_string(),
            area_unlock_runes_thanks: thanks::DEFAULT_RUNES.to_string(),
            show_dungeon_entries: true,
            show_boss_calls: true,
            show_loot_drops: true,
            show_realm_warnings: true,
            show_dust_full: true,
            show_exaltations: true,
            custom_clip_buttons: Default::default(),
            pending_clip_buttons_save: false,
            season_warnings: realmhound_core::settings::SeasonWarningSettings::default(),
            season_name: String::new(),
            battlepass_name: String::new(),
            season_reset: None,
            battlepass_reset: None,
            pending_actions: Vec::new(),
            discovery_scope: 0,
            seen_unmatched_mods: HashSet::new(),
        }
    }

    /// Apply all persisted Live Feed settings to the panel's local mirrors.
    /// Called by the app on startup and whenever
    /// the settings modal changes them. Recomputes callouts on existing dungeon
    /// entries so setting changes apply retroactively.
    pub fn apply_live_feed_settings(
        &mut self,
        settings: &realmhound_core::settings::LiveFeedSettings,
    ) {
        // Detect whether callout-affecting settings changed (so existing feed
        // entries can be re-rendered).
        let event_mod_learning_changed = self.learn_event_mods != settings.learn_event_mods
            || self.learn_event_mods_runs != settings.learn_event_mods_runs;
        let callout_settings_changed = self.dungeon_name_style != settings.dungeon_name_style
            || self.loot_label != settings.loot_label
            || self.dust_label != settings.dust_label
            || self.xp_label != settings.xp_label
            || self.loot_threshold != settings.loot_threshold
            || self.dust_threshold != settings.dust_threshold
            || self.xp_threshold != settings.xp_threshold
            || self.call_event_mods != settings.call_event_mods
            || self.learn_event_mods != settings.learn_event_mods
            || self.learn_event_mods_runs != settings.learn_event_mods_runs
            || self.realm_status != settings.realm_status
            || self.realm_status_threshold != settings.realm_status_threshold
            || self.nexus_marker != settings.nexus_marker
            || self.callout_percent != settings.callout_percent
            || self.reward_mods != settings.reward_mods
            || self.dungeon_name_overrides != settings.dungeon_name_overrides;

        self.call_for_party = settings.call_for_party;
        self.include_server_name = settings.include_server_name;
        self.include_realm_name = settings.include_realm_name;
        self.dungeon_join_position = settings.dungeon_join_position;
        self.event_join_position = settings.event_join_position;
        self.dungeon_name_style = settings.dungeon_name_style;
        self.event_name_style = settings.event_name_style;
        self.event_add_upcoming = settings.event_add_upcoming;
        self.loot_label = settings.loot_label;
        self.dust_label = settings.dust_label;
        self.xp_label = settings.xp_label;
        self.loot_threshold = settings.loot_threshold;
        self.dust_threshold = settings.dust_threshold;
        self.xp_threshold = settings.xp_threshold;
        self.call_event_mods = settings.call_event_mods;
        self.learn_event_mods = settings.learn_event_mods;
        self.learn_event_mods_runs = settings.learn_event_mods_runs.clamp(
            *realmhound_core::settings::LEARN_EVENT_MOD_RUNS_RANGE.start(),
            *realmhound_core::settings::LEARN_EVENT_MOD_RUNS_RANGE.end(),
        );
        self.realm_status = settings.realm_status;
        self.realm_status_threshold = settings.realm_status_threshold;
        self.nexus_marker = settings.nexus_marker;
        self.callout_percent = settings.callout_percent;
        self.reward_mods = settings.reward_mods.clone();
        self.dungeon_name_overrides = settings.dungeon_name_overrides.clone();
        self.event_name_overrides = settings.event_name_overrides.clone();
        self.alien_adept_prefix = settings.alien_adept_prefix.clone();
        self.alien_veteran_prefix = settings.alien_veteran_prefix.clone();
        self.alien_wave4_boss = settings.alien_wave4_boss;

        self.loot_filters = LootFilters::from_live_feed_settings(&settings.filters);
        self.prop_filters = PropertyFilters::from_live_feed_settings(&settings.filters);
        self.dust_display_mode = settings.dust_display_mode;
        self.materials_display_mode = settings.materials_display_mode;
        self.show_dms = settings.show_dm_in_live_feed;
        self.show_dms_filter = settings.filters.show_dms;
        self.show_who_roster = settings.show_who_roster;
        self.show_key_pops = settings.show_key_pops;
        self.show_area_unlocks = settings.show_area_unlocks;
        self.key_pop_thanks = settings.key_pop_thanks.clone();
        self.area_unlock_inc_thanks = settings.area_unlock_inc_thanks.clone();
        self.area_unlock_vial_thanks = settings.area_unlock_vial_thanks.clone();
        self.area_unlock_runes_thanks = settings.area_unlock_runes_thanks.clone();
        self.show_dungeon_entries = settings.show_dungeon_entries;
        self.show_boss_calls = settings.show_boss_calls;
        self.show_loot_drops = settings.show_loot_drops;
        self.show_realm_warnings = settings.show_realm_warnings;
        self.show_dust_full = settings.show_dust_full;
        self.show_exaltations = settings.show_exaltations;
        self.custom_clip_buttons = settings.custom_clip_buttons.clone();
        self.season_warnings = settings.season_warnings.clone();

        if event_mod_learning_changed {
            let now = self.event_mod_now();
            let runs = self.learn_event_mods_runs.clamp(
                *realmhound_core::settings::LEARN_EVENT_MOD_RUNS_RANGE.start(),
                *realmhound_core::settings::LEARN_EVENT_MOD_RUNS_RANGE.end(),
            ) as usize;
            reconcile_event_mod_tags(
                &mut self.dungeon_mod_sets,
                &mut self.dungeon_event_tags,
                now,
                self.learn_event_mods,
                runs,
            );
        }
        if callout_settings_changed {
            self.recompute_dungeon_callouts();
        }
    }

    fn event_mod_now(&self) -> std::time::SystemTime {
        self.event_instant
            .map(system_time_from_instant)
            .unwrap_or_else(std::time::SystemTime::now)
    }

    /// Apply the shared season / battlepass config, parsing
    /// the user-entered reset times into absolute UTC instants used by the
    /// pinned end-of-cycle warnings.
    pub fn apply_season_config(&mut self, season: &realmhound_core::settings::SeasonConfig) {
        self.season_name = season.season_name.clone();
        self.battlepass_name = season.battlepass_name.clone();
        self.season_reset = realmhound_core::season::reset_to_datetime(&season.reset);
        self.battlepass_reset =
            realmhound_core::season::battlepass_target(season, chrono::Utc::now());
    }

    /// The realm-status suffix for a dungeon callout (`in a closing realm` or
    /// `in 74% realm`), or `None` when the mode is off, the realm the dungeon was
    /// entered from is unknown, or its score is below the configured threshold.
    ///
    /// `realm_score` must already be gated on the realm still being the one the
    /// dungeon was entered from: naming a score from a realm the player has since
    /// left would be wrong.
    fn realm_status_suffix(&self, realm_score: Option<i32>) -> Option<String> {
        crate::panels::dungeon_callout::realm_status_suffix(
            self.realm_status,
            self.realm_status_threshold,
            realm_score,
        )
    }

    /// Mods the session has seen in *every* one of the last
    /// [`LiveFeedSettings::learn_event_mods_runs`] entries of `dungeon`, with at
    /// least one of those entries carrying the mod as its only own: the signature
    /// of a mod the game applies to the instance itself during an event instead
    /// of rolling it.
    ///
    /// This complements the curated [`EVENT_PRESET_MODS`] table: the game files
    /// cannot mark an event mod (they all ship as `ROLLABLE`), so a new event is
    /// only recognizable from the traffic itself. Empty while the feature is off
    /// and until enough entries of the dungeon have been seen, so a single
    /// coincidence can't hide a real roll.
    ///
    /// [`LiveFeedSettings::learn_event_mods_runs`]: realmhound_core::settings::LiveFeedSettings::learn_event_mods_runs
    /// [`EVENT_PRESET_MODS`]: realmhound_core::dungeon_modifiers::EVENT_PRESET_MODS
    fn learned_event_mods(&self, dungeon: &str) -> Vec<String> {
        let runs = self.learn_event_mods_runs.clamp(
            *realmhound_core::settings::LEARN_EVENT_MOD_RUNS_RANGE.start(),
            *realmhound_core::settings::LEARN_EVENT_MOD_RUNS_RANGE.end(),
        ) as usize;
        effective_event_mods(
            &self.dungeon_mod_sets,
            &self.dungeon_event_tags,
            dungeon,
            self.learn_event_mods,
            runs,
            self.event_mod_now(),
        )
    }

    /// Adopt the worker-owned learned modifier sets.
    pub fn set_learned_mod_sets(
        &mut self,
        sets: std::collections::HashMap<String, Vec<Vec<String>>>,
    ) {
        self.dungeon_mod_sets = sets;
        self.learned_from_worker = true;
    }

    /// Adopt the worker-owned active event-mod tags.
    pub fn set_learned_event_tags(&mut self, tags: EventModTagsByDungeon) {
        self.dungeon_event_tags = tags;
        self.learned_from_worker = true;
    }

    /// Record a dungeon entry's modifier set locally; the worker's published
    /// set replaces this on the next feed revision.
    fn remember_dungeon_mods(&mut self, dungeon: &str, modifier_tokens: &[String]) {
        let runs = self.learn_event_mods_runs.clamp(
            *realmhound_core::settings::LEARN_EVENT_MOD_RUNS_RANGE.start(),
            *realmhound_core::settings::LEARN_EVENT_MOD_RUNS_RANGE.end(),
        ) as usize;
        let now = self.event_mod_now();
        remember_dungeon_mods_tracked(
            &mut self.dungeon_mod_sets,
            &mut self.dungeon_event_tags,
            dungeon,
            modifier_tokens,
            now,
            self.learn_event_mods,
            runs,
        );
    }

    /// Borrow the current dungeon-callout formatting parameters from the panel's
    /// settings mirrors. `origin_status` is the named origin to append (see
    /// [`Self::realm_status_suffix`] and [`Self::push_dungeon`]: the realm score
    /// of the realm the dungeon was entered from, or `in nex`), when any;
    /// `learned_event_mods` are the mods this session has recognized as applied
    /// by an event.
    fn dungeon_callout_params<'a>(
        &'a self,
        origin_status: Option<&'a str>,
        learned_event_mods: &'a [String],
    ) -> crate::panels::dungeon_callout::DungeonCalloutParams<'a> {
        crate::panels::dungeon_callout::DungeonCalloutParams {
            name_style: self.dungeon_name_style,
            name_overrides: &self.dungeon_name_overrides,
            loot_label: self.loot_label,
            dust_label: self.dust_label,
            xp_label: self.xp_label,
            loot_threshold: self.loot_threshold,
            dust_threshold: self.dust_threshold,
            xp_threshold: self.xp_threshold,
            call_event_mods: self.call_event_mods,
            percent: self.callout_percent,
            reward_mods: &self.reward_mods,
            learned_event_mods,
            origin_status,
        }
    }

    /// Recompute callouts on all existing dungeon entries using the current
    /// settings mirrors. Called when callout-affecting settings change so that
    /// existing feed entries reflect the new formatting.
    fn recompute_dungeon_callouts(&mut self) {
        // Copy the settings mirrors out of `self` so the mutable pass over the
        // entries doesn't conflict with the immutable borrows the parameters need.
        let current_realm = self.realm_name.clone();
        // Learned event mods per dungeon, resolved before that mutable pass.
        let dungeons: Vec<String> = self.dungeon_mod_sets.keys().cloned().collect();
        let learned_event_mods: HashMap<String, Vec<String>> = dungeons
            .into_iter()
            .map(|name| {
                let mods = self.learned_event_mods(&name);
                (name, mods)
            })
            .collect();
        let params = crate::panels::dungeon_callout::DungeonCalloutParams {
            name_style: self.dungeon_name_style,
            name_overrides: &self.dungeon_name_overrides,
            loot_label: self.loot_label,
            dust_label: self.dust_label,
            xp_label: self.xp_label,
            loot_threshold: self.loot_threshold,
            dust_threshold: self.dust_threshold,
            xp_threshold: self.xp_threshold,
            call_event_mods: self.call_event_mods,
            percent: self.callout_percent,
            reward_mods: &self.reward_mods,
            learned_event_mods: &[],
            origin_status: None,
        };
        let realm_mode = self.realm_status;
        let realm_threshold = self.realm_status_threshold;
        let nexus_marker = self.nexus_marker;
        for entry in &mut self.entries {
            if let FeedEntry::Dungeon(d) = entry {
                // The realm status is only named while the realm the dungeon was
                // entered from is still the one we are in (or last saw): leaving
                // it for another realm or the nexus drops the suffix.
                let score = d
                    .realm_score_percent
                    .filter(|_| d.realm_name.is_some() && d.realm_name == current_realm);
                let realm_status = crate::panels::dungeon_callout::realm_status_suffix(
                    realm_mode,
                    realm_threshold,
                    score,
                );
                // A dungeon opened in the Nexus names that instead (the same slot:
                // an entry originates in one place only).
                let origin_status = match realm_status {
                    Some(status) => Some(status),
                    None if d.entered_from_nexus => nexus_marker.text().map(str::to_string),
                    None => None,
                };
                let learned = learned_event_mods.get(&d.dungeon_name);
                let params = crate::panels::dungeon_callout::DungeonCalloutParams {
                    origin_status: origin_status.as_deref(),
                    learned_event_mods: learned.map(Vec::as_slice).unwrap_or_default(),
                    ..params
                };
                d.callout = crate::panels::dungeon_callout::dungeon_callout_for(
                    &d.dungeon_name,
                    &d.modifier_tokens,
                    &params,
                );
            }
        }
    }

    /// Assemble a full clipboard callout from a bare body (no `/p`, server name,
    /// realm name, or join marker), applying the party prefix, short server name,
    /// realm name, and join marker placement.
    ///
    /// Layout: `[/p ][j ][<SERVER> ][<REALM> ]<body>[ j]` where `j` is placed
    /// right after the `/p` prefix when configured to the beginning, or appended
    /// at the end.
    ///
    /// `join` is the marker placement to use, which differs between dungeon and
    /// event callouts.
    ///
    /// `server` is the server name to prefix (when enabled). Callers pass the
    /// server captured on the feed entry (e.g. `boss.server_name` or
    /// `dungeon.server_name`) so an old row copies the server it was seen on.
    ///
    /// `realm` is the realm name to include (when enabled). Same capture logic.
    fn assemble_callout(
        &self,
        body: &str,
        server: Option<&str>,
        realm: Option<&str>,
        join: realmhound_core::settings::JoinPosition,
    ) -> String {
        crate::panels::dungeon_callout::assemble_callout(
            body,
            server,
            realm,
            join,
            self.call_for_party,
            self.include_server_name,
            self.include_realm_name,
        )
    }

    /// Initialize dust state from cached account data.
    pub fn init_dust_from_account_data(
        &mut self,
        account_data: &realmhound_core::vault::AccountData,
    ) {
        if let Some(ref regular) = account_data.regular_dust {
            self.dust_state.regular = Some(regular.clone());
        }
        if let Some(ref seasonal) = account_data.seasonal_dust {
            self.dust_state.seasonal = Some(seasonal.clone());
        }
    }

    /// Update dust amounts from a DustUpdated event. Pushes a Live Feed
    /// notification for each dust type that just transitioned to full. The first
    /// observation of an account only seeds state, so an account already at cap
    /// on login does not spam notifications.
    pub fn update_dust(&mut self, amounts: DustAmounts, is_seasonal: bool) {
        self.dust_state.update(amounts, is_seasonal);
        self.is_seasonal = is_seasonal;
    }

    /// Set the current character's seasonal status (for display emphasis).
    pub fn set_seasonal(&mut self, is_seasonal: bool) {
        self.is_seasonal = is_seasonal;
    }

    /// Current dust amounts for both account types (rendered in the top bar).
    pub fn dust_state(&self) -> &DustState {
        &self.dust_state
    }

    /// Whether the current character is seasonal.
    pub fn is_seasonal(&self) -> bool {
        self.is_seasonal
    }

    /// How the forge-dust readout should arrange the two accounts.
    pub fn dust_display_mode(&self) -> realmhound_core::settings::DustDisplayMode {
        self.dust_display_mode
    }

    /// How the forge-materials readout should arrange the two accounts.
    pub fn materials_display_mode(&self) -> realmhound_core::settings::MaterialsDisplayMode {
        self.materials_display_mode
    }

    // === Realm Status Bar Methods ===

    /// Set the server name (from IP address lookup). Called when a new server
    /// connection to a known nexus IP is detected. Unmapped IPs (in-realm and
    /// dungeon backend hosts) are ignored so the last known name persists.
    ///
    /// A *named* host is always a region hub (the Nexus and the other hub
    /// spaces); realm and dungeon backends are unmapped. Since a dungeon instance
    /// runs on the host that ran the portal used to enter it, connecting to a
    /// named host right after entering a dungeon means that instance is running
    /// on the hub, i.e. its portal was popped in the Nexus. That is the only way
    /// to name the origin when the entry never loaded a Nexus map at all -- a
    /// party-call join from a realm teleports straight into the instance.
    pub fn set_server_name(&mut self, name: String) {
        self.server_name = Some(name);
        // The hubs are the only hosts RH can name, so being named one right now
        // means the client just connected to a hub: either the Nexus itself or a
        // dungeon instance running on it. Remember it for the entry that is about
        // to arrive (see [`Self::push_dungeon`]), and let the entry that already
        // exists claim it here.
        self.hub_host_hint = Some(std::time::Instant::now());
        self.note_hub_hosted_dungeon();
    }

    /// Mark the dungeon just entered as opened in the Nexus, for the case where
    /// its host turned out to be the hub (see [`Self::set_server_name`]).
    fn note_hub_hosted_dungeon(&mut self) {
        if !self.currently_in_dungeon || self.left_from_dungeon {
            return;
        }
        let marked = match self.entries.front_mut() {
            Some(FeedEntry::Dungeon(entry))
                if !entry.entered_from_nexus
                    && entry.entered_at.elapsed() < NEXUS_ORIGIN_WINDOW =>
            {
                entry.entered_from_nexus = true;
                tracing::debug!(
                    "[LIVE_FEED] '{}' is hosted on a hub server: naming it as opened in the nexus",
                    entry.dungeon_name
                );
                true
            }
            _ => false,
        };
        if marked {
            self.recompute_dungeon_callouts();
        }
    }

    /// Authoritatively set the header server and realm from a `/server` command
    /// reply. Unlike IP lookup or MapInfo (which can be stale when you join a
    /// realm via another server's party), `/server` is always correct about the
    /// current server and realm, so it overrides both. Passing `None` for the
    /// realm means a hub (Nexus/Vault/etc.), which clears realm state.
    pub fn apply_server_command(&mut self, server: String, realm: Option<String>) {
        self.server_name = Some(server);
        match realm {
            Some(r) => {
                // A different realm than we were tracking invalidates any score
                // and castle-close countdown we were showing; the name is
                // authoritative, that transient state isn't.
                let same = self.realm_name.as_deref() == Some(r.as_str());
                self.realm_name = Some(r);
                // Don't touch currently_in_dungeon here: a `/server` reply
                // reports the parent realm even while you're inside a dungeon,
                // so clearing the flag would wrongly hide the dungeon portal
                // icon and suppress the Oryx-lag warning. MapChanged is the
                // authoritative source for dungeon state.
                if !same {
                    self.realm_score = None;
                    self.is_score_stale = false;
                    self.castle_timer_expires_at = None;
                    self.realm_closed = false;
                }
            }
            None => {
                // A `/server` reply reads "<Server> Nexus" both in the real
                // Nexus/hub and inside a dungeon that was *opened from* the
                // Nexus (the reply mirrors the dungeon's parent area), so it
                // can't tell the two apart. It therefore must not clear
                // `currently_in_dungeon` -- doing so wrongly erased the dungeon
                // portal icon for Nexus-opened dungeons. MapChanged is
                // the authoritative source for dungeon state and clears the flag
                // on the real exit to the Nexus. Realm-only state is still safe
                // to clear here.
                self.realm_name = None;
                self.realm_score = None;
                self.is_score_stale = false;
                self.castle_timer_expires_at = None;
                self.realm_closed = false;
            }
        }
    }

    /// Parse realm_name field (e.g., "NexusPortal.Meridian") to extract the realm name.
    /// The format is "Prefix.RealmName" with a dot separator.
    /// Returns the realm name part, or None if no dot separator.
    fn parse_realm_name_for_realm(realm_name: &str) -> Option<String> {
        if realm_name.is_empty() {
            return None;
        }
        // Format: "NexusPortal.Meridian" -> "Meridian"
        let parts: Vec<&str> = realm_name.splitn(2, '.').collect();
        if parts.len() == 2 && !parts[1].is_empty() {
            Some(parts[1].to_string())
        } else {
            None
        }
    }

    /// Update location state from MapInfo packet data.
    ///
    /// Logic:
    /// - Server name is set separately via set_server_name() from IP lookup
    /// - If entering a realm (has realm score): Store fresh realm data
    /// - If entering dungeon (no realm score but had previous realm): Keep realm data, mark stale
    /// - If entering Nexus/Vault: Clear realm data
    ///
    /// Data format notes:
    /// - `display_name`: readable map name (e.g., "Nexus", "Spider Den", "Realm of the Mad God")  
    /// - `realm_name_field`: "NexusPortal.RealmName" in realms (e.g., "NexusPortal.Medusa"),
    ///   or just location name elsewhere (e.g., "Nexus")
    pub fn update_location(
        &mut self,
        display_name: &str,
        realm_name_field: &str,
        current_score: i32,
        max_score: i32,
    ) {
        self.location_name = format_dungeon_name(display_name);

        // Check if we're in a realm (has valid score)
        let in_realm = max_score > 0;
        // Remember what the map this update replaces was before overwriting it: a
        // dungeon call only names the realm score when its portal was opened in a
        // realm (see `push_dungeon`). Realms are the only maps MapInfo reports a
        // score for, so the Oryx areas, hubs and dungeons all clear this.
        self.left_from_realm = self.map_is_realm;
        self.map_is_realm = in_realm;
        // A hub space (Nexus/Vault/Guild Hall/Bazaar) is where a dungeon can be
        // opened with a key or a portal. Realm entries reached from one are not
        // hub entries: they report their own map name (Meridian, Hearth, ...) and
        // a realm score.
        self.left_from_hub = self.map_is_hub;
        self.map_is_hub = is_hub_map(display_name);
        // Standing in a hub space is itself the origin signal for whatever is
        // entered from there, so a hint from connecting to that hub is spent (and
        // a stale one must not label a dungeon entered from a realm later on).
        if self.map_is_hub {
            self.hub_host_hint = None;
        }

        // Parse realm name from realm_name field (e.g., "NexusPortal.Medusa" -> "Medusa")
        // Server name comes from IP lookup, not from this field
        let parsed_realm = Self::parse_realm_name_for_realm(realm_name_field);
        // A dungeon reports the area it was opened in: `NexusPortal.<Realm>` for
        // one entered through a realm portal, and the plain Nexus for one opened
        // in a hub (a hub is not a realm, so the game has no realm name to
        // report). That makes the field the instance's own statement of where it
        // was opened, and the only origin signal a party call gives us -- the entry
        // never loads a hub map, and the instance's host need not be one RH can
        // name. It is read whatever we came from (a realm, or another dungeon).
        self.nexus_parent_dungeon =
            !in_realm && !self.map_is_hub && realm_field_is_hub(realm_name_field);
        if !in_realm && !self.map_is_hub && crate::processing::health::pipeline_logs_enabled() {
            tracing::debug!(
                "[LIVE_FEED] entering '{display_name}': realm field '{realm_name_field}' \
                 (came from realm={}, hub={})",
                self.left_from_realm,
                self.left_from_hub
            );
        }
        if let Some(realm) = parsed_realm {
            if in_realm {
                // Realm entry - only cancel a pending castle teleport countdown
                // when this is actually a *different* realm than before. If
                // it's the same realm we're returning to (e.g. after diving
                // into a dungeon from a closed realm), the countdown must
                // keep running uninterrupted.
                let same_realm = self
                    .realm_name
                    .as_ref()
                    .map(|r| r == &realm)
                    .unwrap_or(false);
                if !same_realm {
                    self.castle_timer_expires_at = None;
                    self.realm_closed = false;
                }
                self.realm_name = Some(realm);
                self.realm_score = Some((current_score, max_score));
                self.is_score_stale = false;
            } else {
                // Entering dungeon - check if it's from a different realm than we tracked
                let same_realm = self
                    .realm_name
                    .as_ref()
                    .map(|r| r == &realm)
                    .unwrap_or(false);

                if same_realm && self.realm_score.is_some() {
                    // Same realm - keep score but mark stale
                    self.is_score_stale = true;
                } else {
                    // Different realm or no previous score - clear score (unknown for this realm)
                    self.realm_score = None;
                    self.is_score_stale = false;
                }

                // Update to new realm name
                self.realm_name = Some(realm);
            }
        } else if !realm_name_field.is_empty() {
            // Single word realm_name (no dot) - this is Nexus/Vault/etc
            // Clear realm state (but keep server name from IP lookup)
            self.castle_timer_expires_at = None;
            self.realm_closed = false;
            self.realm_name = None;
            self.realm_score = None;
            self.is_score_stale = false;
        } else {
            // Empty realm_name - clear realm state only
            self.castle_timer_expires_at = None;
            self.realm_closed = false;
            self.realm_name = None;
            self.realm_score = None;
            self.is_score_stale = false;
        }
    }

    /// Update realm score from RealmScoreUpdate packet.
    /// This means we're actively in a realm, so clear stale flag.
    pub fn update_realm_score(&mut self, score: i32) {
        if let Some((_, max)) = self.realm_score {
            self.realm_score = Some((score, max));
            self.is_score_stale = false;
        } else if let Some(max) = self.get_max_realm_score() {
            // We have a stored max but score tuple was cleared somehow
            self.realm_score = Some((score, max));
            self.is_score_stale = false;
        }
        // If we don't have max_score, we can't update meaningfully
    }

    /// Get max realm score if stored (for RealmScoreUpdate handling).
    fn get_max_realm_score(&self) -> Option<i32> {
        self.realm_score.map(|(_, max)| max)
    }

    /// Clear all realm state (on disconnect/reconnect).
    pub fn clear_realm_state(&mut self) {
        self.server_name = None;
        self.realm_name = None;
        self.location_name.clear();
        self.realm_score = None;
        self.is_score_stale = false;
        self.currently_in_dungeon = false;
        self.left_from_dungeon = false;
        self.map_is_realm = false;
        self.left_from_realm = false;
        self.map_is_hub = false;
        self.left_from_hub = false;
        self.hub_host_hint = None;
        self.nexus_parent_dungeon = false;
        self.castle_timer_expires_at = None;
        self.realm_closed = false;
        self.apply_realm_discovery(DiscoveryEvent::Reset {
            at: std::time::Instant::now(),
        });
    }

    /// Get the realm score as a percentage (0-100), or None if no score.
    pub fn get_score_percent(&self) -> Option<i32> {
        self.realm_score.map(|(current, max)| {
            if max > 0 {
                ((current as f32 / max as f32) * 100.0).floor() as i32
            } else {
                0
            }
        })
    }

    /// Get color for score percentage based on urgency thresholds.
    /// 0-49%: Green, 50-84%: Yellow/Orange, 85-100%: Red
    fn score_color(percent: i32) -> Color32 {
        if percent < 50 {
            Color32::from_rgb(18, 219, 0) // Green - safe
        } else if percent < 85 {
            Color32::from_rgb(255, 128, 15) // Yellow/Orange - moderate
        } else {
            Color32::from_rgb(222, 56, 61) // Red - urgent
        }
    }

    /// Render the realm status inline for the header row: `Server | Location |
    /// [Realm] | Score%`, sized to its content so the callout toggles sit right
    /// after it. Returns true if clicked (for copy-to-clipboard handling).
    /// Falls back to the "Live Feed" title when there is no location/realm data.
    fn render_status_inline(&self, ui: &mut Ui) -> bool {
        // Fallback to the tab title when there's nothing to show.
        if self.location_name.is_empty() && self.server_name.is_none() {
            ui.label(
                RichText::new("Live Feed")
                    .heading()
                    .color(Color32::from_rgb(100, 200, 255)),
            );
            return false;
        }

        let text_color = Color32::from_rgb(176, 176, 176); // Light gray
        let separator_color = Color32::from_rgb(80, 80, 100);
        let font = egui::FontId::proportional(15.0);

        // Build the colored text segments.
        let mut segments: Vec<(String, Color32)> = Vec::new();
        let in_realm = self.realm_score.is_some() && !self.is_score_stale;
        let has_location_content = in_realm && self.realm_name.is_some()
            || !in_realm && (!self.location_name.is_empty() || self.realm_name.is_some());
        let has_score = self.get_score_percent().is_some();

        if let Some(ref server) = self.server_name {
            segments.push((server.clone(), text_color));
            if has_location_content || has_score {
                segments.push((" | ".to_string(), separator_color));
            }
        }
        if in_realm {
            if let Some(ref realm) = self.realm_name {
                segments.push((realm.clone(), text_color));
            }
        } else {
            if !self.location_name.is_empty() {
                segments.push((self.location_name.clone(), text_color));
            }
            if let Some(ref realm) = self.realm_name {
                segments.push((" | ".to_string(), separator_color));
                segments.push((realm.clone(), text_color));
            }
        }
        if let Some(percent) = self.get_score_percent() {
            segments.push((" | ".to_string(), separator_color));
            let score_color = Self::score_color(percent);
            let score_text = if percent >= 100 {
                "CLOSED".to_string()
            } else if self.is_score_stale {
                format!("~{}%", percent)
            } else {
                format!("{}%", percent)
            };
            segments.push((score_text, score_color));
        }

        // Measure the laid-out galleys to size the clickable element.
        let galleys: Vec<(std::sync::Arc<egui::Galley>, Color32)> = segments
            .iter()
            .map(|(t, c)| {
                (
                    ui.fonts_mut(|f| f.layout_no_wrap(t.clone(), font.clone(), *c)),
                    *c,
                )
            })
            .collect();
        let total_w: f32 = galleys.iter().map(|(g, _)| g.rect.width()).sum();
        let height = galleys
            .iter()
            .map(|(g, _)| g.rect.height())
            .fold(0.0_f32, f32::max)
            .max(20.0);

        // Click-to-copy only when we have realm context and realm isn't closed.
        let is_closed = self.get_score_percent().map_or(false, |p| p >= 100);
        let copyable = self.realm_score.is_some() && !is_closed;
        let sense = if copyable {
            egui::Sense::click()
        } else {
            egui::Sense::hover()
        };
        let (rect, response) = ui.allocate_exact_size(egui::vec2(total_w, height), sense);

        let mut x = rect.left();
        let center_y = rect.center().y;
        let painter = ui.painter();
        for (galley, color) in galleys {
            let w = galley.rect.width();
            let h = galley.rect.height();
            painter.galley(egui::pos2(x, center_y - h / 2.0), galley, color);
            x += w;
        }

        if copyable {
            if response.hovered() {
                ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
            }
            let tooltip = if self.is_score_stale {
                "Last known realm score \u{2022} Click to copy /p command"
            } else {
                "Click to copy /p command"
            };
            let clicked = response.clicked();
            response.hover_tip(tooltip);
            clicked
        } else {
            false
        }
    }

    /// Build the /p command string for clipboard copy.
    fn build_copy_command(&self) -> String {
        let mut parts = Vec::new();

        if let Some(ref server) = self.server_name {
            parts.push(server.clone());
        }

        // Use realm name if available, otherwise location
        if let Some(ref realm) = self.realm_name {
            parts.push(realm.clone());
        } else if !self.location_name.is_empty() {
            parts.push(self.location_name.clone());
        }

        // Add score if available
        if let Some(percent) = self.get_score_percent() {
            parts.push(format!("{}%", percent));
        }

        format!("/p {}", parts.join(" "))
    }

    // === End Realm Status Bar Methods ===

    /// Apply a realm-entity discovery to the feed.
    /// Restore durable state that the bounded event history may have evicted.
    pub fn apply_feed_current(&mut self, current: &crate::processing::contract::FeedCurrent) {
        self.server_name = current.server_name.clone();
        self.realm_name = current.realm_name.clone();
        self.realm_score = current.realm_score;
        self.is_score_stale = current.is_score_stale;
        self.realm_closed = current.realm_closed;
        self.castle_timer_expires_at = current.castle_deadline;
        self.hub_host_hint = current.hub_host_hint;
        if let Some(location) = &current.location {
            self.location_name = format_dungeon_name(&location.display_name);
            self.currently_in_dungeon = location.is_dungeon;
        }
        if let Some((amounts, is_seasonal)) = &current.dust {
            self.update_dust(amounts.clone(), *is_seasonal);
        }
        if let Some(is_seasonal) = current.is_seasonal {
            self.set_seasonal(is_seasonal);
        }
        self.map_is_realm = current.map_is_realm;
        self.left_from_realm = current.left_from_realm;
        self.map_is_hub = current.map_is_hub;
        self.left_from_hub = current.left_from_hub;
        if let Some(at) = current.discovery_reset_at {
            for entry in &mut self.entries {
                if let FeedEntry::BossCall(boss) = entry {
                    if let Some(discovery) = &mut boss.discovery {
                        if discovery.scope != current.discovery_scope {
                            discovery.stop_timer(at);
                        }
                    }
                }
            }
        }
        self.discovery_scope = current.discovery_scope;
        self.apply_discovery_state(&current.discoveries);
        if let Some(origin) = &current.dungeon_origin {
            if let Some(FeedEntry::Dungeon(entry)) = self.entries.iter_mut().find(
                |entry| matches!(entry, FeedEntry::Dungeon(d) if d.map_seed == origin.map_seed),
            ) {
                entry.server_name = origin.server_name.clone();
                entry.realm_name = origin.realm_name.clone();
                entry.realm_score_percent = origin.realm_score_percent;
                entry.entered_from_nexus = origin.entered_from_nexus;
            }
            self.recompute_dungeon_callouts();
        }
    }

    /// Reconcile discovery rows with the durable per-object state, so an
    /// evicted lifecycle event cannot leave stale flags behind.
    fn apply_discovery_state(&mut self, states: &[crate::processing::contract::DiscoveryState]) {
        for state in states {
            let matches = |entry: &FeedEntry| {
                matches!(entry, FeedEntry::BossCall(boss)
                if boss.boss_id == state.object_type && boss.discovery.as_ref().is_some_and(|d|
                    d.scope == state.scope && (state.object_type == CRYSTAL_TYPE
                        || d.object_id == state.object_id)))
            };
            if !self.entries.iter().any(matches) {
                self.push_discovery_entry(
                    state.object_id,
                    state.object_type,
                    state.timestamp,
                    state.last_message,
                    state.packet_seen,
                    state.absent_since,
                );
            }
            if let Some(FeedEntry::BossCall(boss)) =
                self.entries.iter_mut().find(|entry| matches(entry))
            {
                boss.timestamp = state.timestamp;
                if let Some(discovery) = &mut boss.discovery {
                    discovery.object_id = state.object_id;
                    discovery.packet_seen = state.packet_seen;
                    discovery.defeated = state.defeated;
                    discovery.absent_since = state.absent_since;
                    discovery.last_message = state.last_message;
                    if let Some(at) = state.defeated_at {
                        discovery.stop_timer(at);
                    }
                }
            }
        }
    }

    /// Apply one authoritative context update from the worker snapshot.
    pub fn apply_context_event(
        &mut self,
        event: &crate::processing::contract::FeedContextEvent,
        at: DateTime<Utc>,
    ) {
        use crate::processing::contract::FeedContextEvent;
        // Anchor times carried by the snapshot must not shift with the repaint.
        let observed = std::time::Instant::now()
            - chrono::Utc::now()
                .signed_duration_since(at)
                .to_std()
                .unwrap_or_default();
        match event {
            FeedContextEvent::Location {
                display_name,
                realm_name,
                current_realm_score,
                max_realm_score,
                is_dungeon,
            } => {
                self.update_location(
                    display_name,
                    realm_name,
                    *current_realm_score,
                    *max_realm_score,
                );
                self.left_from_dungeon = self.currently_in_dungeon;
                self.currently_in_dungeon = *is_dungeon;
                if !*is_dungeon {
                    // Row lifecycle comes from `DungeonLeft` in the event window.
                    self.clear_dungeon_signature();
                    self.pending_portal_spawn = None;
                }
                self.portal_spawns.clear();
            }
            FeedContextEvent::ServerName(name) => self.set_server_name(name.clone()),
            FeedContextEvent::ServerCommand { server, realm } => {
                self.apply_server_command(server.clone(), realm.clone())
            }
            FeedContextEvent::DustUpdated {
                amounts,
                is_seasonal,
            } => self.update_dust(amounts.clone(), *is_seasonal),
            FeedContextEvent::Seasonal(is_seasonal) => self.set_seasonal(*is_seasonal),
            FeedContextEvent::RealmScore(score) => self.update_realm_score(*score),
            FeedContextEvent::RealmClosed => self.force_realm_closed_at(observed),
            FeedContextEvent::Discovery { scope, event } => {
                if !matches!(event, DiscoveryEvent::Reset { .. }) {
                    self.discovery_scope = *scope;
                }
                self.apply_realm_discovery(event.clone());
                self.discovery_scope = *scope;
            }
            FeedContextEvent::PortalSpawned { object_id } => {
                self.portal_spawns.entry(*object_id).or_insert(observed);
            }
            FeedContextEvent::PortalUsed { object_id } => {
                self.pending_portal_spawn = self.portal_spawns.get(object_id).copied();
            }
            FeedContextEvent::DungeonTimerFrozen {
                map_seed,
                elapsed_ms,
            } => self.apply_dungeon_freeze(*map_seed, *elapsed_ms),
        }
    }

    pub fn apply_realm_discovery(&mut self, event: DiscoveryEvent) {
        match event {
            DiscoveryEvent::Reset { at } => {
                for entry in &mut self.entries {
                    if let FeedEntry::BossCall(boss) = entry {
                        if let Some(discovery) = &mut boss.discovery {
                            discovery.stop_timer(at);
                        }
                    }
                }
                self.discovery_scope = self.discovery_scope.wrapping_add(1);
            }
            DiscoveryEvent::Discovered {
                object_id,
                object_type,
                notify: _,
                timestamp,
            } => {
                self.push_discovery_entry(
                    Some(object_id),
                    object_type,
                    timestamp,
                    None,
                    true,
                    None,
                );
            }
            DiscoveryEvent::CrystalMessage {
                object_id,
                notify: _,
                at,
                timestamp,
                packet_seen,
                absent_since,
            } => {
                self.push_discovery_entry(
                    object_id,
                    CRYSTAL_TYPE,
                    timestamp,
                    Some(at),
                    packet_seen,
                    absent_since,
                );
            }
            DiscoveryEvent::Removed { object_id, at } => {
                for entry in &mut self.entries {
                    if let FeedEntry::BossCall(boss) = entry {
                        if let Some(discovery) = &mut boss.discovery {
                            if discovery.scope == self.discovery_scope
                                && discovery.object_id == Some(object_id)
                            {
                                discovery.absent_since = Some(at);
                            }
                        }
                    }
                }
            }
            DiscoveryEvent::Defeated { object_id, at } => {
                for entry in &mut self.entries {
                    if let FeedEntry::BossCall(boss) = entry {
                        if let Some(discovery) = &mut boss.discovery {
                            if discovery.scope == self.discovery_scope
                                && discovery.object_id == Some(object_id)
                            {
                                discovery.defeated = true;
                                discovery.stop_timer(at);
                            }
                        }
                    }
                }
            }
        }
    }

    fn push_discovery_entry(
        &mut self,
        object_id: Option<i32>,
        object_type: i32,
        timestamp: DateTime<Local>,
        message_at: Option<std::time::Instant>,
        packet_seen: bool,
        absent_since: Option<std::time::Instant>,
    ) -> bool {
        let existing = self.entries.iter().position(|entry| {
            matches!(entry, FeedEntry::BossCall(boss)
                if boss.boss_id == object_type
                    && boss.discovery.as_ref().is_some_and(|d|
                        d.scope == self.discovery_scope
                            && (object_type == CRYSTAL_TYPE || d.object_id == object_id)))
        });
        let mut boss = if let Some(index) = existing {
            if let Some(id) = self.entry_ids.remove(index) {
                self.measured_heights.remove(&id);
            }
            let Some(FeedEntry::BossCall(boss)) = self.entries.remove(index) else {
                return false;
            };
            boss
        } else {
            let name = match object_type {
                CRYSTAL_TYPE => "Mysterious Crystal",
                JAILER_TYPE => "Spectral Jailer",
                TOTALIA_TYPE => "Totalia the Malevolent",
                _ => return false,
            };
            let mut boss = BossCallEntry::new(
                object_type,
                name.to_string(),
                self.server_name.clone(),
                self.realm_name.clone(),
            );
            boss.discovery = Some(DiscoveryEntry {
                scope: self.discovery_scope,
                object_id,
                packet_seen,
                defeated: false,
                absent_since,
                last_message: None,
                stopped_elapsed: None,
            });
            boss
        };
        if let Some(discovery) = &mut boss.discovery {
            discovery.object_id = object_id.or(discovery.object_id);
            if packet_seen {
                discovery.packet_seen = true;
                discovery.absent_since = absent_since;
            }
            if let Some(at) = message_at {
                discovery.last_message = Some(at);
                discovery.stopped_elapsed = None;
            }
        }
        boss.timestamp = timestamp;
        self.push_entry(FeedEntry::BossCall(boss));
        existing.is_none()
    }

    /// Push a new entry to the feed.
    /// Automatically evicts oldest entries if the feed exceeds MAX_FEED_ENTRIES.
    pub fn push_entry(&mut self, mut entry: FeedEntry) {
        self.stamp_pending_event(&mut entry);
        // Add to front (newest first)
        self.entries.push_front(entry);
        let id = self.next_entry_id;
        self.next_entry_id = self.next_entry_id.wrapping_add(1);
        self.entry_ids.push_front(id);

        // Evict oldest if over capacity; the worker still keeps the full session.
        while self.entries.len() > MAX_FEED_ENTRIES {
            self.entries.pop_back();
            if let Some(evicted_id) = self.entry_ids.pop_back() {
                self.measured_heights.remove(&evicted_id);
            }
            self.trimmed_history = true;
        }
        self.entries_rev = self.entries_rev.wrapping_add(1);

        // Trigger scroll to top if auto-scroll is enabled
        if self.auto_scroll {
            self.needs_scroll_to_top = true;
        }
    }

    /// Build the row with the worker's time, before it is pushed.
    fn stamp_pending_event(&self, entry: &mut FeedEntry) {
        if let Some(timestamp) = self.event_time {
            entry.set_timestamp(timestamp);
        }
        if let Some(instant) = self.event_instant {
            entry.set_entered_at(instant);
        }
    }

    /// Push a loot drop entry.
    pub fn push_loot(&mut self, drop: &ProcessedLootDrop) {
        self.push_entry(FeedEntry::Loot(LootEntry::from_drop(drop)));
    }

    fn current_filter_key(&self) -> FeedFilterKey {
        FeedFilterKey {
            entries_rev: self.entries_rev,
            loot_filters: self.loot_filters.clone(),
            prop_filters: self.prop_filters,
            show_loot_drops: self.show_loot_drops,
            show_dms: self.show_dms,
            show_dms_filter: self.show_dms_filter,
            show_who_roster: self.show_who_roster,
            show_dungeon_entries: self.show_dungeon_entries,
            show_boss_calls: self.show_boss_calls,
            show_realm_warnings: self.show_realm_warnings,
            show_dust_full: self.show_dust_full,
            show_exaltations: self.show_exaltations,
        }
    }

    fn estimated_entry_height(entry: &FeedEntry) -> f32 {
        match entry {
            FeedEntry::Loot(_) => 45.0,
            FeedEntry::BossCall(_) => 52.0,
            FeedEntry::Dungeon(d) => {
                if d.mods.is_empty() {
                    40.0
                } else {
                    54.0
                }
            }
            _ => 40.0,
        }
    }

    fn refresh_layout_cache(&mut self, avail_w_px: i32) {
        let width_changed = avail_w_px != self.measured_width_px;
        if width_changed {
            self.measured_width_px = avail_w_px;
            self.measured_heights.clear();
        }
        let key = self.current_filter_key();
        if let Some(cache) = self.layout_cache.as_mut() {
            if cache.key == key {
                if width_changed {
                    for (slot, &idx) in cache.row_heights.iter_mut().zip(&cache.visible_indices) {
                        if let Some(entry) = self.entries.get(idx) {
                            *slot = Self::estimated_entry_height(entry);
                        }
                    }
                }
                return;
            }
        }
        let mut visible_indices = Vec::with_capacity(self.entries.len());
        let mut row_heights = Vec::with_capacity(self.entries.len());
        for (idx, entry) in self.entries.iter().enumerate() {
            if self.entry_passes_filter(entry) {
                visible_indices.push(idx);
                let h = self
                    .entry_ids
                    .get(idx)
                    .and_then(|id| self.measured_heights.get(id).copied())
                    .unwrap_or_else(|| Self::estimated_entry_height(entry));
                row_heights.push(h);
            }
        }
        self.layout_cache = Some(FeedLayoutCache {
            key,
            visible_indices,
            row_heights,
        });
    }

    /// Whether an entry is shown under the active feed filters. Loot entries are
    /// filtered by bag type and item properties; each notification/warning
    /// category (DMs, who, dungeons, boss calls, loot, realm warnings, dust)
    /// also has its own Live Feed visibility toggle. Kick alerts always pass.
    fn entry_passes_filter(&self, entry: &FeedEntry) -> bool {
        match entry {
            FeedEntry::Loot(loot) => {
                self.show_loot_drops
                    && self.loot_filters.is_visible(loot.bag_type)
                    && self.prop_filters.matches_items(&loot.items)
            }
            FeedEntry::DirectMessage(_) => self.show_dms && self.show_dms_filter,
            FeedEntry::WhoRoster(_) => self.show_who_roster,
            FeedEntry::Dungeon(_) => self.show_dungeon_entries,
            FeedEntry::BossCall(_) => self.show_boss_calls,
            FeedEntry::Warning(_) => self.show_realm_warnings,
            FeedEntry::DustFull(_) => self.show_dust_full,
            FeedEntry::Exaltation(_) => self.show_exaltations,
            _ => true,
        }
    }

    /// Snapshot the active loot filters into a persistable settings struct.
    fn current_filter_settings(&self) -> realmhound_core::settings::LiveFeedFilterSettings {
        let mut s = realmhound_core::settings::LiveFeedFilterSettings::default();
        self.loot_filters.write_to_live_feed_settings(&mut s);
        self.prop_filters.write_to_live_feed_settings(&mut s);
        s.show_dms = self.show_dms_filter;
        s
    }

    /// Push a boss callout entry. Returns `true` when the caller should play the
    /// notification sound.
    ///
    /// Captures current server and realm name for historical reference.
    ///
    /// Mysterious Crystal messages share one discovery entry per realm scope.
    /// For every other boss, repeated callouts for the same boss in the
    /// same realm within `BOSS_CALL_DEDUP_WINDOW` are suppressed (one Live Feed
    /// entry, one sound).
    #[cfg(test)]
    fn push_boss_call(&mut self, boss_id: i32, boss_name: String) -> bool {
        self.push_boss_call_with_origin(
            boss_id,
            boss_name,
            self.server_name.clone(),
            self.realm_name.clone(),
        )
    }

    fn push_boss_call_with_origin(
        &mut self,
        boss_id: i32,
        boss_name: String,
        server: Option<String>,
        realm: Option<String>,
    ) -> bool {
        if boss_id == CRYSTAL_TYPE || boss_name.contains("Mysterious Crystal") {
            return self.push_discovery_entry(
                None,
                CRYSTAL_TYPE,
                Local::now(),
                Some(std::time::Instant::now()),
                false,
                None,
            );
        }
        let now = self.event_time.unwrap_or_else(Local::now);
        for entry in &self.entries {
            if let FeedEntry::BossCall(existing) = entry {
                // Queued discoveries can predate neighboring UI-created rows.
                if now.signed_duration_since(existing.timestamp) > BOSS_CALL_DEDUP_WINDOW {
                    continue;
                }
                // Scope dedup to the current realm so an identical boss in a
                // different realm entered within the window still notifies.
                // Match on display name rather than id so encounters that
                // share a name across variant object ids (e.g. the Permafrost
                // Lord spawn variants 3871 / 8174) collapse into one entry.
                if existing.boss_name == boss_name && existing.realm_name == realm {
                    return false;
                }
            }
        }
        // When a new Alien Invasion wave spawns, the previous wave(s) in the
        // same realm are superseded: fade them out and make them non-copyable.
        if Self::is_alien_wave(&boss_name) {
            for entry in &mut self.entries {
                if let FeedEntry::BossCall(existing) = entry {
                    if existing.realm_name == realm && Self::is_alien_wave(&existing.boss_name) {
                        existing.expired = true;
                    }
                }
            }
        }
        self.push_entry(FeedEntry::BossCall(BossCallEntry::new(
            boss_id, boss_name, server, realm,
        )));
        true
    }

    /// Whether a boss callout is an Alien Invasion wave (Adept or Veteran).
    /// Subsequent waves in the same realm supersede earlier ones.
    fn is_alien_wave(boss_name: &str) -> bool {
        boss_name.starts_with("Alien Invasion") && boss_name.contains("Wave")
    }

    /// Push a kick alert entry.
    pub fn push_kick_alert(&mut self, player_name: String) {
        self.push_entry(FeedEntry::KickAlert(KickAlertEntry::new(player_name)));
    }

    /// Push a join request alert for a banned player trying to join.
    pub fn push_join_request_alert(&mut self, player_name: String) {
        self.push_entry(FeedEntry::KickAlert(KickAlertEntry::join_request(
            player_name,
        )));
    }

    /// Push a watchlist alert entry.
    pub fn push_watch_alert(&mut self, player_name: String) {
        self.push_entry(FeedEntry::WatchAlert(WatchAlertEntry::new(player_name)));
    }

    /// Push a join request alert for a watched player trying to join.
    pub fn push_watch_join_request_alert(&mut self, player_name: String) {
        self.push_entry(FeedEntry::WatchAlert(WatchAlertEntry::join_request(
            player_name,
        )));
    }

    /// Push a direct-message entry.
    pub fn push_dm(&mut self, sender: String, text: String) {
        self.push_entry(FeedEntry::DirectMessage(DmEntry::new(sender, text)));
    }

    /// Push a `/who` roster entry from already-sorted names.
    pub fn push_who_roster(&mut self, names: Vec<String>) {
        self.push_entry(FeedEntry::WhoRoster(WhoRosterEntry::new(names)));
    }

    /// Push a public dungeon key-pop entry.
    pub fn push_key_pop(
        &mut self,
        key_id: i32,
        dungeon_name: String,
        opener: String,
        thankable: bool,
    ) {
        self.push_entry(FeedEntry::KeyPop(KeyPopEntry::new(
            key_id,
            dungeon_name,
            opener,
            thankable,
        )));
    }

    /// Push a special area-unlock entry (single-item pop or combined monuments).
    pub fn push_area_unlock(
        &mut self,
        title: String,
        kind: AreaUnlockKind,
        contributions: Vec<(i32, String)>,
        thanks: Vec<(String, String)>,
    ) {
        self.push_entry(FeedEntry::AreaUnlock(AreaUnlockEntry::new(
            title,
            kind,
            contributions,
            thanks,
        )));
    }

    /// The custom area-unlock "thank you" templates currently in effect.
    fn area_unlock_thanks(&self) -> AreaUnlockThanks<'_> {
        AreaUnlockThanks {
            inc: &self.area_unlock_inc_thanks,
            vial: &self.area_unlock_vial_thanks,
            runes: &self.area_unlock_runes_thanks,
        }
    }

    /// Assemble an area-unlock entry's clipboard message from the current
    /// templates, or `None` when the local player popped it alone.
    fn area_unlock_callout(&self, unlock: &AreaUnlockEntry) -> Option<String> {
        unlock.callout(&self.area_unlock_thanks())
    }

    pub fn push_warning(&mut self, text: String, severity: WarningSeverity, copyable: bool) {
        self.push_entry(FeedEntry::Warning(WarningEntry::new(
            text, severity, copyable,
        )));
    }

    #[cfg(test)]
    pub fn force_realm_closed(&mut self) {
        self.force_realm_closed_at(std::time::Instant::now());
    }

    /// Start the castle countdown from the worker's observation time.
    fn force_realm_closed_at(&mut self, now: std::time::Instant) {
        if let Some((_, max)) = self.realm_score {
            self.realm_score = Some((max, max));
            self.is_score_stale = false;
        }
        // The realm is closing and the Oryx endgame begins; dungeons opened with
        // a key inside the castle areas from here on stay callable.
        self.realm_closed = true;
        // Start the castle teleport countdown; ignore repeated
        // realm-close messages so the window isn't reset each time.
        if self.castle_timer_expires_at.is_none() {
            self.castle_timer_expires_at = Some(now + CASTLE_TELEPORT_WINDOW);
        }
    }

    /// Remaining time until the castle teleport, if a realm-close countdown is
    /// active.
    fn castle_timer_remaining(&self, now: std::time::Instant) -> Option<std::time::Duration> {
        self.castle_timer_expires_at
            .map(|expiry| expiry.saturating_duration_since(now))
    }

    /// Object id for "Guild Explanation Portal" (RealmEye's reference sprite
    /// for the Guild Hall entrance, see realmeye.com/wiki/guild-hall). The
    /// actual `GuildHallPortal`-class object has no renderable texture in the
    /// local client assets, so this decorative Nexus portal (properly classed
    /// `Portal`, id `0x0748`) is used as the Guild Hall icon instead.
    const GUILD_HALL_PORTAL_OBJECT_ID: i32 = 1864;

    /// Object id for "Cloth Bazaar Portal" (`DisplayId` "Grand Bazaar",
    /// `Class` `Portal`, id `0x0750`) - the Grand Bazaar entrance portal, see
    /// realmeye.com/wiki/grand-bazaar. Hardcoded like the Guild Hall icon so
    /// it doesn't depend on the local asset extraction resolving the same
    /// display name.
    const BAZAAR_PORTAL_OBJECT_ID: i32 = 1872;

    /// Object ids for Oryx's non-joinable special areas (see
    /// `MapInfoPacket::is_non_joinable_special`). Matches the ids already used
    /// for dungeon-entry portal sprites in `dungeon_portals.rs`, except Oryx's
    /// Sanctuary which has no hardcoded entry there.
    const ORYX_CASTLE_PORTAL_OBJECT_ID: i32 = 3465;
    const ORYX_CHAMBER_PORTAL_OBJECT_ID: i32 = 1588;
    const ORYX_SANCTUARY_PORTAL_OBJECT_ID: i32 = 6218;
    const WINE_CELLAR_PORTAL_OBJECT_ID: i32 = 578;

    /// Location icon shown to the left of the Server.World status text.
    /// Vault/Guild Hall/Grand Bazaar/Pet Yard/Daily Quest Room
    /// (Tinkerer) get their own sprite, Nexus and an active realm resolve to
    /// their portal sprites, and unrecognized locations show nothing.
    fn location_icon(&self) -> Option<TabIconSprite> {
        // Actively in a realm: show the realm portal regardless of the raw
        // display name (varies by realm type).
        if self.realm_score.is_some() && !self.is_score_stale {
            return Some(TabIconSprite::ObjectId(1796)); // Realm portal (gray arch)
        }

        let name = self.location_name.trim().to_lowercase();
        // The server's actual display name is the single word "Guildhall" (no
        // space), and gains a level suffix as it's upgraded ("Guildhall II"/
        // "III"/"IV") or is renamed at max level ("Grand Guildhall"). Compare
        // whitespace-insensitively so "Guild Hall" variants also match, since
        // every level uses the same portal sprite.
        let compact_name: String = name.chars().filter(|c| !c.is_whitespace()).collect();
        if compact_name.contains("guildhall") {
            return Some(TabIconSprite::ObjectId(Self::GUILD_HALL_PORTAL_OBJECT_ID));
        }
        // The Bazaar has gone by several display names over time ("Bazaar",
        // "Cloth Bazaar", "Grand Bazaar") plus "Marketplace"; all resolve to
        // the same portal (mirrors the name set in
        // `MapInfoPacket::is_hub_or_realm`).
        if compact_name.contains("bazaar") || compact_name == "marketplace" {
            return Some(TabIconSprite::ObjectId(Self::BAZAAR_PORTAL_OBJECT_ID));
        }
        // Oryx's non-joinable special areas: reduce to alphanumerics only
        // (mirrors `MapInfoPacket::is_non_joinable_special`) so both the
        // possessive ("Oryx's Castle") and plain ("Oryx Castle") spellings of
        // the display name match.
        let canon: String = name.chars().filter(|c| c.is_ascii_alphanumeric()).collect();
        match canon.as_str() {
            "oryxscastle" | "oryxcastle" => {
                return Some(TabIconSprite::ObjectId(Self::ORYX_CASTLE_PORTAL_OBJECT_ID))
            }
            "oryxschamber" | "oryxchamber" => {
                return Some(TabIconSprite::ObjectId(Self::ORYX_CHAMBER_PORTAL_OBJECT_ID))
            }
            "oryxssanctuary" | "oryxsanctuary" => {
                return Some(TabIconSprite::ObjectId(
                    Self::ORYX_SANCTUARY_PORTAL_OBJECT_ID,
                ))
            }
            "winecellar" => {
                return Some(TabIconSprite::ObjectId(Self::WINE_CELLAR_PORTAL_OBJECT_ID))
            }
            _ => {}
        }

        match name.as_str() {
            "vault" => Some(TabIconSprite::ObjectId(1824)), // Vault Portal
            "pet yard" => Some(TabIconSprite::SheetIndex("lofiObj3", 0x0d)), // Pet Yard Portal
            "daily quest room" => Some(TabIconSprite::ObjectId(5974)), // Daily Quest Portal (Tinkerer)
            "nexus" => get_dungeon_portal_map()
                .get_portal_id("Nexus")
                .map(TabIconSprite::ObjectId),
            // Inside a dungeon: show that dungeon's own portal sprite (the same
            // id resolved for its feed entry), so the location icon matches the
            // map. A realm close overrides this with the countdown timer, which
            // is handled ahead of this in the header render.
            _ if self.currently_in_dungeon => get_dungeon_portal_map()
                .get_portal_id(&self.location_name)
                .map(TabIconSprite::ObjectId),
            _ => None,
        }
    }

    /// Whether the DM-in-live-feed feature is enabled (mirrors setting).
    pub fn dm_display_enabled(&self) -> bool {
        self.show_dms
    }

    /// Push a dungeon-entered entry.
    ///
    /// `dungeon_name` is the raw map display name (localization keys are
    /// normalized for display). Consecutive entries for the same dungeon
    /// instance (same `fp` seed, name, modifiers, grade) are suppressed to
    /// avoid duplicates on repeated MapInfo packets. A new instance of the
    /// same dungeon type (different `fp`) always produces a fresh entry.
    #[cfg(test)]
    pub fn push_dungeon(
        &mut self,
        fp: i32,
        dungeon_name: &str,
        modifier_tokens: &[String],
        grade: Option<String>,
    ) {
        self.push_dungeon_with_origin(fp, dungeon_name, modifier_tokens, grade, None);
    }

    fn push_dungeon_with_origin(
        &mut self,
        fp: i32,
        dungeon_name: &str,
        modifier_tokens: &[String],
        grade: Option<String>,
        origin: Option<&crate::processing::contract::DungeonOrigin>,
    ) {
        // Warn once per unique unmatched modifier token set per session.
        let mut unmatched: Vec<String> = modifier_tokens
            .iter()
            .filter(|t| realmhound_core::dungeon_modifiers::modifier_info(t).is_none())
            .cloned()
            .collect();
        if !unmatched.is_empty() {
            unmatched.sort();
            unmatched.dedup();
            if self.seen_unmatched_mods.insert(unmatched.clone()) {
                tracing::warn!(
                    "[LIVE_FEED] Unmatched dungeon modifiers for '{}': {:?}",
                    dungeon_name,
                    unmatched
                );
            }
        }

        let portal_id = get_dungeon_portal_map().get_portal_id(dungeon_name);
        let display_name = format_dungeon_name(dungeon_name);
        // Anchor the countdown to the observed portal spawn (always < 30s ago)
        // when known, else fall back to entry time. A pending anchor older than
        // the join window can't belong to the portal we just entered (it lives
        // only 30s), so treat it as unknown. Without a real spawn anchor the
        // window is only estimated (e.g. joined via a party call).
        // Freshness and the deadline use the entry time, not the repaint time, so
        // recovering an old dungeon cannot mint a new join window.
        let now = origin
            .and_then(|origin| origin.entered_at)
            .or(self.event_instant)
            .unwrap_or_else(std::time::Instant::now);
        let fresh_spawn = self
            .pending_portal_spawn
            .filter(|spawn| now.saturating_duration_since(*spawn) < DUNGEON_JOIN_WINDOW);
        let fresh_spawn = origin.map_or(fresh_spawn, |origin| origin.portal_anchor);
        let estimated = fresh_spawn.is_none();
        let anchor = fresh_spawn.unwrap_or(now);
        // Realm status is only called for dungeons entered through a portal from
        // a realm: a party-call join (estimated window) belongs to no realm of
        // its own, and a dungeon keyed open in the Nexus, inside another dungeon
        // or in the Oryx areas (Castle/Chamber/Wine Cellar/Sanctuary) is not a
        // realm entry -- the realm score is only remembered there, not current.
        let realm_score_percent = if let Some(origin) = origin {
            origin.realm_score_percent
        } else if estimated || !self.left_from_realm {
            None
        } else {
            self.get_score_percent()
        };
        let realm_status = self.realm_status_suffix(realm_score_percent);
        // Named origin of the call, resolved in the same slot as the realm status
        // (a dungeon is opened either in a realm or at the Nexus, never both). The
        // map we came *from* decides it: a portal used in a hub space (Nexus,
        // Vault, Guild Hall, Bazaar) or a party call out of one. Realm entries
        // reached from a hub keep their own map names (Meridian, Hearth, ...), so
        // they never set this.
        //
        // A party call that teleports us straight into a Nexus-opened instance
        // loads no hub map at all: the only hint is the host we end up on, which
        // is named *before* the instance's MapInfo arrives (the client connects
        // first). That buffered hint is claimed here -- by the entry it belongs
        // to -- and by [`Self::note_hub_hosted_dungeon`] when it arrived last.
        let hub_hosted = self
            .hub_host_hint
            .is_some_and(|at| at.elapsed() < NEXUS_ORIGIN_WINDOW);
        if hub_hosted {
            self.hub_host_hint = None;
            tracing::debug!(
                "[LIVE_FEED] connected to a hub host just before '{display_name}': naming it as opened in the nexus"
            );
        }
        // The instance's own MapInfo said it belongs to no realm although we came
        // from one, so it was opened in the Nexus (see
        // [`Self::nexus_parent_dungeon`]).
        let nexus_parent = std::mem::take(&mut self.nexus_parent_dungeon);
        if nexus_parent {
            tracing::debug!(
                "[LIVE_FEED] '{display_name}' names no realm of its own: naming it as opened in the nexus"
            );
        }
        let entered_from_nexus = origin
            .map_or(self.left_from_hub || hub_hosted || nexus_parent, |origin| {
                origin.entered_from_nexus
            });
        let origin_status = match realm_status {
            Some(status) => Some(status),
            None if entered_from_nexus => self.nexus_marker.text().map(str::to_string),
            None => None,
        };
        // Suppress repeated MapInfo packets for the same dungeon *before* anything
        // is recorded for it: the game re-sends the same map info, and a duplicate
        // is not another run of the dungeon. Counting one as a run would let a
        // single instance teach event-mod learning that an ordinary mod is an
        // event preset, which would then stop it being called.
        let signature = (
            fp,
            display_name.clone(),
            modifier_tokens.to_vec(),
            grade.clone(),
        );
        if self.last_dungeon_signature.as_ref() == Some(&signature) {
            return;
        }
        // Recognize (and remember) the mods this event applies to every instance
        // of this dungeon, so calls stop advertising a mod nobody rolled.
        if !self.learned_from_worker {
            self.remember_dungeon_mods(&display_name, modifier_tokens);
        }
        let learned_event_mods = self.learned_event_mods(&display_name);
        let params = self.dungeon_callout_params(origin_status.as_deref(), &learned_event_mods);
        let mut entry = DungeonEntry::new(
            display_name,
            portal_id,
            modifier_tokens,
            grade,
            &params,
            origin.map_or_else(
                || self.server_name.clone(),
                |origin| origin.server_name.clone(),
            ),
            origin.map_or_else(
                || self.realm_name.clone(),
                |origin| origin.realm_name.clone(),
            ),
            realm_score_percent,
            anchor,
            estimated,
        );
        entry.map_seed = fp;
        entry.entered_at = now;
        entry.entered_from_nexus = entered_from_nexus;

        // Genuinely new dungeon: consume the spawn anchor and expire any prior
        // still-active dungeon entry (you can't call a dungeon you just left).
        self.pending_portal_spawn = None;
        self.deactivate_active_dungeons();

        self.last_dungeon_signature = Some(signature);
        // A realm at 100% is closing, so a dungeon entered from within it can't
        // be joined -- expire it immediately. Once the realm has fully closed
        // and the Oryx endgame has begun (`realm_closed`), a new dungeon can
        // only be a key-opened instance inside the castle areas, which stays
        // joinable. The natural Oryx areas (Castle/Chamber/Wine
        // Cellar/Sanctuary) never reach here -- they aren't dungeon feed entries.
        if !origin.map_or(self.realm_closed, |origin| origin.realm_closed)
            && origin
                .map_or_else(
                    || self.get_score_percent(),
                    |origin| origin.realm_score_percent,
                )
                .is_some_and(|p| p >= 100)
        {
            entry.deactivate();
        }
        // The run may have ended before this row was recovered.
        if let Some(elapsed) = self.pending_freezes.remove(&fp) {
            entry.frozen_elapsed_ms = Some(elapsed);
        }
        self.push_entry(FeedEntry::Dungeon(entry));
    }

    /// Force-expire every still-active dungeon entry in the feed. Called when the
    /// player changes maps, since they can no longer join the dungeon they left.
    /// Also settles the live run timer to a fallback (time-in-dungeon) value for
    /// any entry that has not already been frozen by the authoritative
    /// CombatManager freeze (e.g. non-groupable dungeons it does not track).
    fn deactivate_active_dungeons(&mut self) {
        // Use the leave event's time, or a recovered run would count the time
        // the window spent unpainted.
        let now = self.event_instant.unwrap_or_else(std::time::Instant::now);
        for entry in self.entries.iter_mut() {
            if let FeedEntry::Dungeon(d) = entry {
                d.expires_at = now;
                if d.frozen_elapsed_ms.is_none() {
                    d.frozen_elapsed_ms = Some(now.duration_since(d.entered_at).as_millis() as i64);
                }
            }
        }
    }

    /// Settle the live dungeon run timer for the row matching `map_seed` to the
    /// CombatManager's committed per-run elapsed. Overrides any earlier fallback
    /// freeze so the authoritative (entry -> final boss death) value wins.
    pub fn apply_dungeon_freeze(&mut self, map_seed: i32, elapsed_ms: i64) {
        for entry in self.entries.iter_mut().rev() {
            if let FeedEntry::Dungeon(d) = entry {
                if d.map_seed == map_seed {
                    d.frozen_elapsed_ms = Some(elapsed_ms.max(0));
                    return;
                }
            }
        }
        // The row may not exist yet (recovery); apply it when the row arrives.
        self.pending_freezes.insert(map_seed, elapsed_ms.max(0));
    }

    /// Forget the last dungeon signature (call when leaving a dungeon) so that
    /// re-entering the same dungeon produces a new feed entry.
    pub fn clear_dungeon_signature(&mut self) {
        self.last_dungeon_signature = None;
    }

    /// Clear all entries from the feed.
    pub fn clear(&mut self) {
        self.entries.clear();
        self.entry_ids.clear();
        self.measured_heights.clear();
        self.entries_rev = self.entries_rev.wrapping_add(1);
    }

    /// Recover Live Feed events the UI missed while it was not painting. The
    /// worker window is the authority for these entry types.
    /// Apply a whole window in order (tests and any bulk consumer).
    #[cfg(test)]
    pub fn recover_live_events(&mut self, window: &crate::processing::contract::LiveEventWindow) {
        for entry in &window.events {
            self.apply_live_event(entry);
        }
        if let Some(last) = window.events.last() {
            self.recovered_event_seq = self.recovered_event_seq.max(last.seq);
        }
    }

    /// Apply one worker event; callers may interleave this with context events.
    pub fn apply_live_event(&mut self, entry: &crate::processing::contract::LiveEventEntry) {
        use crate::processing::contract::LiveEventView;
        {
            if entry.seq <= self.recovered_event_seq {
                return;
            }
            self.recovered_event_seq = entry.seq;
            let age = chrono::Utc::now()
                .signed_duration_since(entry.at)
                .to_std()
                .unwrap_or_default();
            self.event_time = Some(entry.at.with_timezone(&chrono::Local));
            self.event_instant = Some(
                if let LiveEventView::Dungeon { origin, .. } = &entry.event {
                    origin.entered_at
                } else {
                    None
                }
                .unwrap_or_else(|| {
                    std::time::Instant::now()
                        .checked_sub(age)
                        .unwrap_or_else(std::time::Instant::now)
                }),
            );
            match &entry.event {
                LiveEventView::BossCall {
                    boss_id,
                    name,
                    server_name,
                    realm_name,
                } => {
                    self.push_boss_call_with_origin(
                        *boss_id,
                        name.clone(),
                        server_name.clone(),
                        realm_name.clone(),
                    );
                }
                LiveEventView::KeyPop {
                    opener,
                    key_id,
                    dungeon_name,
                    thankable,
                } => {
                    self.push_key_pop(*key_id, dungeon_name.clone(), opener.clone(), *thankable);
                }
                LiveEventView::AreaUnlock {
                    title,
                    kind,
                    contributions,
                    thanks,
                } => {
                    self.push_area_unlock(
                        title.clone(),
                        *kind,
                        contributions.clone(),
                        thanks.clone(),
                    );
                }
                LiveEventView::Warning {
                    text,
                    severity,
                    copyable,
                } => {
                    self.push_warning(text.clone(), *severity, *copyable);
                }
                LiveEventView::Dm { sender, text } => {
                    if self.dm_display_enabled() {
                        self.push_dm(sender.clone(), text.clone());
                    }
                }
                LiveEventView::Loot(drop) => {
                    self.push_loot(drop);
                }
                LiveEventView::Dungeon {
                    fp,
                    display_name,
                    modifiers,
                    grade,
                    origin,
                } => {
                    self.push_dungeon_with_origin(
                        *fp,
                        display_name,
                        modifiers,
                        grade.clone(),
                        Some(origin),
                    );
                }
                LiveEventView::DungeonLeft => self.deactivate_active_dungeons(),
                LiveEventView::WhoRoster { names } => {
                    if self.show_who_roster {
                        self.push_who_roster(names.clone());
                    }
                }
                LiveEventView::DustFull {
                    is_seasonal,
                    dust_type,
                } => {
                    self.push_entry(FeedEntry::DustFull(DustFullEntry::new(
                        *is_seasonal,
                        *dust_type,
                    )));
                }
                LiveEventView::Exaltation {
                    class_type,
                    stat,
                    current,
                    delta,
                    is_milestone,
                } => {
                    self.push_entry(FeedEntry::Exaltation(ExaltationEntry::new(
                        *class_type,
                        *stat,
                        *current,
                        *delta,
                        *is_milestone,
                    )));
                }
                LiveEventView::KickAlert { name } => {
                    self.push_kick_alert(name.clone());
                }
                LiveEventView::JoinRequestAlert { name } => {
                    self.push_join_request_alert(name.clone());
                }
                LiveEventView::WatchAlert { name } => {
                    self.push_watch_alert(name.clone());
                }
                LiveEventView::WatchJoinRequestAlert { name } => {
                    self.push_watch_join_request_alert(name.clone());
                }
            }
            self.event_time = None;
            self.event_instant = None;
        }
    }

    /// Rebuild the encounter set from the worker snapshot, preserving each
    /// existing encounter's first-seen ordering.
    pub fn apply_encounter_view(&mut self, view: &crate::processing::contract::EncounterSet) {
        let mut next = HashMap::with_capacity(view.encounters.len());
        for encounter in &view.encounters {
            let added_at = self
                .active_encounters
                .get(&encounter.object_id)
                .map(|existing| existing.added_at)
                .unwrap_or_else(std::time::Instant::now);
            next.insert(
                encounter.object_id,
                ActiveEncounter {
                    object_type: encounter.object_type,
                    name: encounter.name.clone(),
                    added_at,
                },
            );
        }
        self.active_encounters = next;
    }

    /// Set a status message that will display briefly.
    fn set_status(&mut self, message: &str) {
        self.status_message = Some((message.to_string(), std::time::Instant::now()));
    }

    /// Copy text to clipboard.
    fn copy_to_clipboard(ctx: &egui::Context, text: &str) {
        ctx.copy_text(text.to_string());
    }

    /// Format timestamp for display.
    fn format_timestamp(timestamp: DateTime<Local>) -> String {
        timestamp.format("%H:%M:%S").to_string()
    }

    /// Render context-aware NPC quick-clip buttons and user-custom buttons.
    #[allow(deprecated)]
    fn render_quick_clip_buttons(
        &mut self,
        ui: &mut Ui,
        sprite_renderer: &mut SpriteRenderer,
        shadcn: &Shadcn,
    ) {
        // Thessal (Ocean Trench only)
        if self.location_name == "Ocean Trench" {
            let resp = Self::render_npc_button(shadcn, ui, sprite_renderer, 1902, "Thessal");
            if resp.clicked() {
                let msg = "He lives and reigns and conquers the world";
                Self::copy_to_clipboard(ui.ctx(), msg);
                self.set_status(&format!("Copied: {}", msg));
            }
        }

        // Umi (Moonlight Village only)
        if self.location_name == "Moonlight Village" {
            let umi_id = ui.make_persistent_id("umi_popup");
            let umi_resp = Self::render_npc_button(shadcn, ui, sprite_renderer, 20601, "Umi");
            if umi_resp.clicked() {
                ui.memory_mut(|mem| mem.toggle_popup(umi_id));
            }

            egui::popup_below_widget(
                ui,
                umi_id,
                &umi_resp,
                egui::PopupCloseBehavior::CloseOnClick,
                |ui| {
                    ui.set_min_width(280.0);
                    let questions = [
                        ("Did you have a favorite dancer?", "Carosburg"),
                        ("What Folktales do you know about?", "The Happy Prince"),
                        ("What kind of foods do you like to eat?", "Mushroom"),
                    ];
                    for (question, answer) in &questions {
                        if ui.button(*question).clicked() {
                            Self::copy_to_clipboard(ui.ctx(), answer);
                            self.set_status(&format!("Copied: {}", answer));
                        }
                    }
                },
            );
        }

        // Custom buttons
        let mut to_delete: Option<usize> = None;
        for idx in 0..self.custom_clip_buttons.len() {
            let is_empty = self.custom_clip_buttons[idx].message.is_empty();
            let label = if self.custom_clip_buttons[idx].label.is_empty() {
                format!("Clip {}", idx + 1)
            } else {
                self.custom_clip_buttons[idx].label.clone()
            };
            let hover = if is_empty {
                "Right-click to configure".to_string()
            } else {
                format!(
                    "Click to copy: {}\nRight-click to edit",
                    self.custom_clip_buttons[idx].message
                )
            };

            let popup_id = ui.make_persistent_id(format!("clip_edit_{idx}"));
            let resp = shadcn.button_compact(ui, &label);
            if resp.clicked() && !is_empty {
                let msg = self.custom_clip_buttons[idx].message.clone();
                Self::copy_to_clipboard(ui.ctx(), &msg);
                self.set_status(&format!("Copied: {}", msg));
            }
            if resp.secondary_clicked() {
                ui.memory_mut(|mem| mem.toggle_popup(popup_id));
            }
            let resp = resp.hover_tip(hover);
            self.render_clip_edit_popup(ui, popup_id, &resp, idx, &mut to_delete, shadcn);
        }

        if let Some(idx) = to_delete {
            self.custom_clip_buttons.remove(idx);
            self.pending_clip_buttons_save = true;
        }

        // Add a new custom button. Capped at 10; the "+" disappears at the cap
        // and returns once a button is deleted.
        const MAX_CUSTOM_CLIP_BUTTONS: usize = 10;
        if self.custom_clip_buttons.len() < MAX_CUSTOM_CLIP_BUTTONS
            && shadcn
                .button_compact(ui, "+")
                .hover_tip("Add a custom clipboard button (10 max)")
                .clicked()
        {
            self.custom_clip_buttons.push(Default::default());
            self.pending_clip_buttons_save = true;
        }
    }

    /// Render the right-click edit popup for a custom clip button.
    #[allow(deprecated)]
    fn render_clip_edit_popup(
        &mut self,
        ui: &mut Ui,
        popup_id: egui::Id,
        below: &egui::Response,
        idx: usize,
        to_delete: &mut Option<usize>,
        shadcn: &Shadcn,
    ) {
        egui::popup_below_widget(
            ui,
            popup_id,
            below,
            egui::PopupCloseBehavior::CloseOnClickOutside,
            |ui| {
                ui.set_min_width(250.0);
                ui.label(RichText::new(format!("Custom Button {}", idx + 1)).strong());
                ui.add_space(4.0);

                ui.horizontal(|ui| {
                    ui.label("Label:");
                    let resp = shadcn.text_edit_counted(
                        ui,
                        &mut self.custom_clip_buttons[idx].label,
                        10,
                        80.0,
                        Some("max 10"),
                    );
                    if resp.changed() {
                        self.pending_clip_buttons_save = true;
                    }
                });

                ui.horizontal(|ui| {
                    ui.label("Message:");
                    let resp = shadcn.text_edit_counted(
                        ui,
                        &mut self.custom_clip_buttons[idx].message,
                        128,
                        200.0,
                        Some("max 128"),
                    );
                    if resp.changed() {
                        self.pending_clip_buttons_save = true;
                    }
                });

                ui.add_space(4.0);
                if ui.button("🗑 Delete button").clicked() {
                    *to_delete = Some(idx);
                    ui.memory_mut(|mem| mem.close_popup(popup_id));
                }
            },
        );
    }

    /// Render an icon button (styled like the custom clipboard buttons) with a
    /// sprite + label. Returns the Response for popup anchoring.
    fn render_npc_button(
        shadcn: &Shadcn,
        ui: &mut Ui,
        sprite_renderer: &mut SpriteRenderer,
        object_id: i32,
        label: &str,
    ) -> egui::Response {
        let (response, icon_rect) = shadcn.icon_button(ui, label);
        sprite_renderer.draw_sprite_in_rect(ui, object_id, icon_rect);
        response
    }
    /// Render the live feed panel UI.
    pub fn render<F, G>(
        &mut self,
        ui: &mut Ui,
        sprite_renderer: &mut SpriteRenderer,
        get_label: F,
        get_appearance: G,
        shadcn: &Shadcn,
    ) where
        F: Fn(i32) -> Option<String>,
        G: Fn(i32) -> Option<(i32, u32, u32)>,
    {
        // Entry visibility under the current filters, cached across frames.
        let avail_w_px = ui.available_width().round() as i32;
        self.refresh_layout_cache(avail_w_px);
        let mut visible_count = self
            .layout_cache
            .as_ref()
            .map_or(0, |c| c.visible_indices.len());
        let mut hidden_count = self.entries.len() - visible_count;

        // Loot filter bar (line 1): hides matching bags from the feed display
        // while loot tracking continues. Snapshot to know when to persist.
        let filters_before = self.loot_filters.clone();
        let prop_before = self.prop_filters;
        let dm_filter_before = self.show_dms_filter;
        let mut status_clicked = false;
        shadcn.header_band(ui, shadcn.secondary_header_fill(), |ui| {
        // Line 1: loot filter bar. Only rendered when loot-drop entries are
        // shown; otherwise this whole row (and its separator) collapses instead
        // of lingering with a lone control. The DMs filter now lives in the
        // header row below next to the other checkboxes.
        if self.show_loot_drops {
            ui.horizontal_wrapped(|ui| {
                ui.set_min_height(28.0);
                render_filter_bar(ui, sprite_renderer, &mut self.loot_filters, &mut self.prop_filters, shadcn);
            });
            shadcn.full_width_separator(ui);
        }

        // Taskbar is now rendered app-wide below the Widget Bar (on every tab),
        // so the Live Feed page no longer draws it here.

        // Header: realm status replaces the old "Live Feed" title (clickable to
        // copy a /p command when in a realm), followed by the callout toggles
        // and the right-hand Clear / Auto-scroll / entry-count cluster.
        let mut clear_clicked = false;
        let mut auto_scroll = self.auto_scroll;
        egui::containers::Sides::new()
            .shrink_left()
            .spacing(8.0)
            .height(Shadcn::BAND_ROW_HEIGHT)
            .show(
                ui,
                |ui| {
                    // Left side wraps: status + callout toggles + quick clip
                    // buttons flow left-to-right and fold onto new lines once the
                    // width Sides leaves for them (after reserving the right
                    // cluster) is full.
                    ui.allocate_ui_with_layout(
                        egui::vec2(ui.available_width(), Shadcn::BAND_ROW_HEIGHT),
                        egui::Layout::left_to_right(egui::Align::Center).with_main_wrap(true),
                        |ui| {
                        // Fixed band height with content vertically centered (same as
                        // band_row) so the toolbar's top/bottom margins stay symmetric
                        // and aligned with the sibling bands. set_min_height would
                        // instead top-pin content, leaving uneven margins. Wrap is on
                        // so clip buttons fold onto a new line once the row is full.
                        ui.spacing_mut().item_spacing.y = 4.0;

            // Realm/Nexus/Vault location icon, reserved to the
            // left of the status text. Shows nothing when there's no location
            // data yet (mirrors render_status_inline's own fallback).
            let show_location = !self.location_name.is_empty() || self.server_name.is_some();
            if show_location {
                ui.add_space(6.0);
                let (icon_rect, _) = ui.allocate_exact_size(
                    egui::vec2(TAB_ICON_SIZE, TAB_ICON_SIZE),
                    egui::Sense::hover(),
                );
                if ui.is_rect_visible(icon_rect) {
                    // Castle teleport countdown after a realm close: replace
                    // the realm portal icon with the same green -> red
                    // depleting-pie timer used for dungeon join countdowns,
                    // then let the portal icon reappear once it elapses.
                    let now = std::time::Instant::now();
                    let castle_remaining = self.castle_timer_remaining(now);
                    if let Some(remaining) = castle_remaining {
                        if remaining.is_zero() {
                            self.castle_timer_expires_at = None;
                            sprite_renderer.render_icon(ui, self.location_icon(), icon_rect);
                        } else {
                            ui.ctx().request_repaint_after(std::time::Duration::from_millis(200));
                            let fraction = remaining.as_secs_f32() / CASTLE_TELEPORT_WINDOW.as_secs_f32();
                            let secs = remaining.as_secs_f32().ceil() as u64;
                            Self::draw_countdown_circle(
                                ui,
                                icon_rect.center(),
                                icon_rect.width() / 2.0,
                                fraction,
                                secs,
                                false,
                            );
                        }
                    } else {
                        sprite_renderer.render_icon(ui, self.location_icon(), icon_rect);
                    }
                }
                ui.add_space(6.0);
            }

            status_clicked = self.render_status_inline(ui);

            // Callout toggles: kept in the tab header (not Settings)
            // so they can be flipped on the fly when switching servers or calling
            // for the realm instead of the party. Persisted via an AppAction.
            ui.add_space(12.0);
            ui.separator();
            ui.add_space(6.0);
            if ui
                .checkbox(&mut self.call_for_party, "Call for the party")
                .hover_tip("Prefix callouts with /p so they post to your party. Turn off to copy the callout without /p.")
                .changed()
            {
                self.pending_header_settings_save = true;
            }
            if ui
                .checkbox(&mut self.include_server_name, "Include server name in callouts")
                .hover_tip("Prefix callouts with the short server name (e.g. USMW2 davy j).")
                .changed()
            {
                self.pending_header_settings_save = true;
            }
            if ui
                .checkbox(&mut self.include_realm_name, "Include realm name in callouts")
                .hover_tip("Include the realm name in callouts (e.g. USMW2 Medusa rav rot j).")
                .changed()
            {
                self.pending_header_settings_save = true;
            }
            // DMs feed filter. Only shown when direct messages are enabled in
            // settings; when disabled the checkbox is removed entirely.
            if self.show_dms
                && ui
                    .checkbox(
                        &mut self.show_dms_filter,
                        RichText::new("DMs").color(ChatType::Whisper.color()).size(12.0),
                    )
                    .hover_tip("Show direct messages in the feed")
                    .changed()
            {
                self.pending_filter_settings_save = true;
            }

                        // Quick clipboard buttons flow inline after the toggles,
                        // filling leftover toolbar width first and wrapping onto
                        // new lines only once the row is full.
                        ui.add_space(6.0);
                        ui.separator();
                        ui.add_space(2.0);
                        self.render_quick_clip_buttons(ui, sprite_renderer, shadcn);
                    });
                },
                |ui| {
                    // Right cluster: Clear / Auto-scroll / Entries (added
                    // right-to-left by Sides). Uses locals so this closure does
                    // not borrow `self`, avoiding a double mutable borrow with the
                    // left side.
                    if shadcn.button_compact(ui, "🗑 Clear").clicked() {
                        clear_clicked = true;
                    }
                    ui.checkbox(&mut auto_scroll, "Auto-scroll");
                    if hidden_count > 0 {
                        ui.label(format!("Entries: {} ({} hidden)", visible_count, hidden_count));
                    } else {
                        ui.label(format!("Entries: {}", visible_count));
                    }
                },
            );

        self.auto_scroll = auto_scroll;
        if clear_clicked {
            self.clear();
            self.set_status("Feed cleared");
            visible_count = 0;
            hidden_count = 0;
        }

        });

        // Recompute counts after the toolbar so DMs and loot-filter toggles from
        // this frame are reflected in the entry count and empty-state.
        if self.loot_filters != filters_before
            || self.prop_filters != prop_before
            || self.show_dms_filter != dm_filter_before
        {
            self.pending_filter_settings_save = true;
            self.refresh_layout_cache(avail_w_px);
            visible_count = self
                .layout_cache
                .as_ref()
                .map_or(0, |c| c.visible_indices.len());
        }

        if status_clicked {
            // Status was clicked - copy /p command to clipboard
            let command = self.build_copy_command();
            Self::copy_to_clipboard(ui.ctx(), &command);
            self.set_status(&format!("Copied: {}", command));
        }

        // Status message (temporary)
        if let Some((msg, time)) = &self.status_message {
            if time.elapsed().as_secs() < 3 {
                ui.label(RichText::new(msg).color(Color32::GREEN));
            } else {
                self.status_message = None;
            }
        }

        // Active Encounters section (fixed at top, not scrolling)
        if ENABLE_ACTIVE_ENCOUNTERS && !self.active_encounters.is_empty() {
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new("Active Encounters:")
                        .size(12.0)
                        .color(Color32::from_rgb(255, 200, 100)),
                );
                ui.add_space(8.0);

                // Sort encounters by time added (newest first = on left)
                let mut encounters: Vec<_> = self.active_encounters.values().collect();
                encounters.sort_by(|a, b| b.added_at.cmp(&a.added_at));

                // Deduplicate by name (multi-segment bosses have same name)
                let mut seen_names: std::collections::HashSet<&str> =
                    std::collections::HashSet::new();
                for encounter in encounters {
                    if seen_names.insert(&encounter.name) {
                        // Render sprite
                        let sprite_size = 24.0;
                        let (rect, response) = ui.allocate_exact_size(
                            egui::vec2(sprite_size, sprite_size),
                            egui::Sense::hover(),
                        );

                        if ui.is_rect_visible(rect) {
                            // Background
                            ui.painter()
                                .rect_filled(rect, 3.0, Color32::from_rgb(50, 40, 40));
                            // Draw sprite using object type ID
                            sprite_renderer.draw_sprite_in_rect(
                                ui,
                                encounter.object_type as i32,
                                rect,
                            );
                        }

                        // Tooltip with name
                        response.hover_tip(&encounter.name);

                        ui.add_space(2.0);
                    }
                }
            });
            shadcn.separator(ui);
        }

        // Pinned end-of-cycle warnings: rendered fixed here, above
        // the scrolling feed and before any empty-state early returns so they
        // remain visible even with no feed entries.
        self.render_pinned_warnings(ui, sprite_renderer, shadcn);

        // Every Live Feed notification category disabled and nothing visible:
        // explain that it's a settings choice rather than showing the generic
        // "No activity yet". Guarded on `visible_count == 0` so always-pass
        // entries (kick alerts) and any enabled warnings that do fire are never
        // hidden by this branch. Warning/dust toggles live in a separate card
        // and are intentionally excluded here so disabling the notification
        // categories is enough to surface this message.
        let all_suppressed = !self.show_dms
            && !self.show_who_roster
            && !self.show_key_pops
            && !self.show_area_unlocks
            && !self.show_dungeon_entries
            && !self.show_boss_calls
            && !self.show_loot_drops;
        if all_suppressed && visible_count == 0 {
            crate::panels::empty_state(
                ui,
                "All notifications are currently suppressed by Live Feed settings.",
                Some("Enable categories under Settings \u{2192} Live Feed to see activity here."),
            );
            return;
        }

        // Empty state
        if self.entries.is_empty() {
            crate::panels::empty_state(
                ui,
                "No activity yet",
                Some("Loot drops, boss callouts, and party alerts will appear here."),
            );
            if self.awaiting_first_map {
                ui.add_space(10.0);
                ui.vertical_centered(|ui| {
                    ui.label(
                        RichText::new(
                            "If you launched RealmHound mid-game, capture begins on your \
                             next map change (entering a realm, dungeon, or Nexus).",
                        )
                        .size(12.0)
                        .color(Color32::from_rgb(220, 190, 90)),
                    );
                });
            }
            return;
        }

        // Everything is hidden by the active filters.
        if visible_count == 0 {
            crate::panels::empty_state(
                ui,
                "All entries hidden by filters",
                Some("Adjust the filter bar above to show loot. Hidden bags are still tracked."),
            );
            return;
        }

        // Scrollable feed (newest at top)
        let mut scroll = ScrollArea::vertical().auto_shrink([false, false]);

        // Only force scroll to top when a new entry was added (not every frame)
        // This allows manual scrolling while auto-scroll is enabled
        if self.needs_scroll_to_top {
            scroll = scroll.vertical_scroll_offset(0.0);
            self.needs_scroll_to_top = false;
        }

        self.refresh_layout_cache(avail_w_px);
        let mut layout_cache = self.layout_cache.take();
        let item_spacing_y = ui.spacing().item_spacing.y;

        scroll.show_viewport(ui, |ui, viewport| {
            let now = std::time::Instant::now();
            let mut name_to_copy: Option<String> = None;
            let mut boss_callout_to_copy: Option<String> = None;
            let mut dungeon_callout_to_copy: Option<String> = None;
            let mut alert_to_dismiss: Option<(DateTime<Local>, String, bool)> = None;
            let mut dm_reply_to_copy: Option<String> = None;
            let mut dm_view_chat: Option<String> = None;
            let mut warning_to_copy: Option<String> = None;
            let mut who_names_to_copy: Option<Vec<String>> = None;
            let mut callout_to_copy: Option<String> = None;

            if let Some(cache) = layout_cache.as_mut() {
                let n = cache.visible_indices.len();
                let mut y = 0.0_f32;
                let mut first = n;
                let mut top_spacer = 0.0_f32;
                for i in 0..n {
                    let h = cache.row_heights[i];
                    if y + h >= viewport.min.y - 60.0 {
                        first = i;
                        top_spacer = y;
                        break;
                    }
                    y += h;
                }
                if top_spacer > 0.0 {
                    ui.add_space(top_spacer);
                }
                let mut cur_y = top_spacer;
                let mut last_rendered = first;
                for i in first..n {
                    if cur_y > viewport.max.y + 60.0 {
                        break;
                    }
                    let entry_idx = cache.visible_indices[i];
                    let start_y = ui.cursor().top();
                    if let Some(entry) = self.entries.get(entry_idx) {
                        match entry {
                            FeedEntry::Loot(loot) => {
                                crate::panels::loot::LootPanel::render_loot_card(
                                    ui,
                                    &loot.record,
                                    sprite_renderer,
                                    shadcn,
                                    &get_label,
                                    &get_appearance,
                                    None,
                                    false,
                                    false,
                                    2.0,
                                );
                            }
                            FeedEntry::BossCall(boss) => {
                                if self.render_boss_entry(ui, boss, sprite_renderer) {
                                    let body = self.build_event_body(boss);
                                    boss_callout_to_copy = Some(self.assemble_callout(
                                        &body,
                                        boss.server_name.as_deref(),
                                        boss.realm_name.as_deref(),
                                        self.event_join_position,
                                    ));
                                }
                            }
                            FeedEntry::KickAlert(alert) => {
                                let (name, dismiss) = self.render_kick_alert(ui, alert, shadcn);
                                if let Some(n) = name {
                                    name_to_copy = Some(n);
                                }
                                if dismiss {
                                    alert_to_dismiss =
                                        Some((alert.timestamp, alert.player_name.clone(), false));
                                }
                            }
                            FeedEntry::WatchAlert(alert) => {
                                if self.render_watch_alert(ui, alert, shadcn) {
                                    alert_to_dismiss =
                                        Some((alert.timestamp, alert.player_name.clone(), true));
                                }
                            }
                            FeedEntry::Dungeon(dungeon) => {
                                if let Some(callout) =
                                    self.render_dungeon_entry(ui, dungeon, sprite_renderer, now)
                                {
                                    dungeon_callout_to_copy = Some(callout);
                                }
                            }
                            FeedEntry::DustFull(dust) => {
                                self.render_dust_full_entry(ui, dust, sprite_renderer);
                            }
                            FeedEntry::Exaltation(exalt) => {
                                self.render_exaltation_entry(ui, exalt, sprite_renderer);
                            }
                            FeedEntry::DirectMessage(dm) => {
                                let action = self.render_dm_entry(ui, dm, sprite_renderer);
                                match action {
                                    DmAction::CopyReply(name) => dm_reply_to_copy = Some(name),
                                    DmAction::ViewChat(name) => dm_view_chat = Some(name),
                                    DmAction::None => {}
                                }
                            }
                            FeedEntry::Warning(warning) => {
                                if self.render_warning_entry(ui, warning) {
                                    warning_to_copy = Some(warning.text.clone());
                                }
                            }
                            FeedEntry::WhoRoster(roster) => {
                                if self.render_who_roster_entry(ui, roster) {
                                    who_names_to_copy = Some(roster.names.clone());
                                }
                            }
                            FeedEntry::KeyPop(keypop) => {
                                if self.render_key_pop_entry(ui, keypop, sprite_renderer) {
                                    callout_to_copy = keypop.callout(&self.key_pop_thanks);
                                }
                            }
                            FeedEntry::AreaUnlock(unlock) => {
                                if self.render_area_unlock_entry(ui, unlock, sprite_renderer) {
                                    callout_to_copy = self.area_unlock_callout(unlock);
                                }
                            }
                        }
                    }
                    let actual_step = (ui.cursor().top() - start_y).max(item_spacing_y);
                    if (actual_step - cache.row_heights[i]).abs() > 0.5 {
                        cache.row_heights[i] = actual_step;
                        if let Some(&id) = self.entry_ids.get(entry_idx) {
                            self.measured_heights.insert(id, actual_step);
                        }
                    }
                    cur_y += actual_step;
                    last_rendered = i + 1;
                }
                if last_rendered < n {
                    let bottom_spacer: f32 = cache.row_heights[last_rendered..n].iter().sum();
                    if bottom_spacer > 0.0 {
                        ui.add_space(bottom_spacer);
                    }
                }
            }

            if self.trimmed_history {
                ui.add_space(6.0);
                ui.label(
                    egui::RichText::new("Older session entries are not shown")
                        .small()
                        .weak(),
                );
            }

            // Handle copy after iteration to avoid borrow issues
            if let Some(name) = name_to_copy {
                let command = format!("/pkick {}", name);
                Self::copy_to_clipboard(ui.ctx(), &command);
                self.set_status(&format!("Copied: {}", command));
            }

            // Handle boss callout copy
            if let Some(callout) = boss_callout_to_copy {
                Self::copy_to_clipboard(ui.ctx(), &callout);
                self.set_status(&format!("Copied: {}", callout));
            }

            // Handle dungeon callout copy (row clicked). The returned value is
            // the fully assembled callout with /p prefix, server name, realm name,
            // and join marker per settings.
            if let Some(command) = dungeon_callout_to_copy {
                Self::copy_to_clipboard(ui.ctx(), &command);
                self.set_status(&format!("Copied: {}", command));
            }

            // Handle warning copy (click on copyable warning entry)
            if let Some(text) = warning_to_copy {
                Self::copy_to_clipboard(ui.ctx(), &text);
                self.set_status(&format!("Copied: {}", text));
            }

            // Handle /who roster copy (names only, one per line).
            if let Some(names) = who_names_to_copy {
                let joined = names.join("\n");
                Self::copy_to_clipboard(ui.ctx(), &joined);
                self.set_status(&format!("Copied {} player names", names.len()));
            }

            // Handle key-pop / area-unlock "Thanks ..." callout copy.
            if let Some(callout) = callout_to_copy {
                Self::copy_to_clipboard(ui.ctx(), &callout);
                self.set_status(&format!("Copied: {}", callout));
            }

            // Handle alert dismiss
            if let Some((ts, name, is_watch)) = alert_to_dismiss {
                let mut i = 0;
                while i < self.entries.len() {
                    let remove = match &self.entries[i] {
                        FeedEntry::KickAlert(alert) if !is_watch => {
                            alert.timestamp == ts && alert.player_name == name
                        }
                        FeedEntry::WatchAlert(alert) if is_watch => {
                            alert.timestamp == ts && alert.player_name == name
                        }
                        _ => false,
                    };
                    if remove {
                        self.entries.remove(i);
                        if let Some(id) = self.entry_ids.remove(i) {
                            self.measured_heights.remove(&id);
                        }
                    } else {
                        i += 1;
                    }
                }
                self.entries_rev = self.entries_rev.wrapping_add(1);
            }

            // Handle DM reply copy (left click)
            if let Some(name) = dm_reply_to_copy {
                let command = format!("/t {} ", name);
                Self::copy_to_clipboard(ui.ctx(), &command);
                self.set_status(&format!("Copied: {}", command));
            }

            // Handle DM view chat (right click -> context menu)
            if let Some(name) = dm_view_chat {
                self.pending_actions
                    .push(super::AppAction::ViewChatWith { sender: name });
            }
        });
        self.layout_cache = layout_cache;
    }

    fn callout_row_clicked(ui: &Ui, response: &egui::Response, active: bool) -> bool {
        if active && response.hovered() {
            ui.painter().rect_filled(
                response.rect,
                4.0,
                Color32::from_rgba_unmultiplied(255, 255, 255, 15),
            );
            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        }
        active && response.clicked()
    }

    /// Render a boss callout entry.
    /// Returns true if clicked.
    fn render_boss_entry(
        &self,
        ui: &mut Ui,
        boss: &BossCallEntry,
        sprite_renderer: &mut SpriteRenderer,
    ) -> bool {
        let sprite_size = 36.0;
        let outline_width = 2.0;
        let total_size = sprite_size + outline_width * 2.0;
        let expired = boss.expired;
        let discovery_elapsed = boss
            .discovery
            .as_ref()
            .and_then(DiscoveryEntry::message_elapsed);
        let now = std::time::Instant::now();
        let stale_at = boss.discovery.as_ref().and_then(DiscoveryEntry::stale_at);
        let previous_map = boss
            .discovery
            .as_ref()
            .is_some_and(|d| d.scope != self.discovery_scope);
        let defeated = boss.discovery.as_ref().is_some_and(|d| d.defeated);
        let dimmed = expired || previous_map || defeated || stale_at.is_some_and(|at| now >= at);
        if !dimmed {
            if let Some(at) = stale_at {
                ui.ctx()
                    .request_repaint_after(at.saturating_duration_since(now));
            }
        }
        let callout_active = !dimmed;
        let expired_grey = INACTIVE_CALLOUT_TEXT;

        let row_height = total_size + 4.0;
        let (row_rect, row_response) = ui.allocate_exact_size(
            egui::vec2(ui.available_width(), row_height),
            if callout_active {
                egui::Sense::click()
            } else {
                egui::Sense::hover()
            },
        );
        let clicked = Self::callout_row_clicked(ui, &row_response, callout_active);

        // Layout content manually within the allocated rect
        let mut x = row_rect.left() + 10.0;
        let center_y = row_rect.center().y;

        // Timestamp (same style as loot entries)
        let time_str = Self::format_timestamp(boss.timestamp);
        let time_color = Color32::GRAY;
        let time_galley =
            ui.painter()
                .layout_no_wrap(time_str, egui::FontId::monospace(12.0), time_color);
        ui.painter().galley(
            egui::pos2(x, center_y - time_galley.rect.height() / 2.0),
            time_galley.clone(),
            time_color,
        );
        x += time_galley.rect.width() + 8.0;

        // Boss sprite with outline
        let sprite_rect = egui::Rect::from_center_size(
            egui::pos2(x + total_size / 2.0, center_y),
            egui::vec2(total_size, total_size),
        );

        let outline_color = if dimmed {
            Color32::TRANSPARENT
        } else {
            Color32::WHITE
        };
        ui.painter().rect_stroke(
            sprite_rect,
            0.0,
            egui::Stroke::new(outline_width, outline_color),
            egui::StrokeKind::Outside,
        );

        // Draw sprite inside the outline
        let inner_sprite_rect = egui::Rect::from_min_size(
            sprite_rect.min + egui::vec2(outline_width, outline_width),
            egui::vec2(sprite_size, sprite_size),
        );
        if dimmed {
            sprite_renderer.draw_outlined_sprite_in_rect_tinted(
                ui,
                boss.boss_id,
                inner_sprite_rect,
                INACTIVE_CALLOUT_SPRITE,
            );
        } else {
            sprite_renderer.draw_sprite_in_rect(ui, boss.boss_id, inner_sprite_rect);
        }
        x += total_size + 6.0;

        // Boss name
        let name_color = if dimmed {
            expired_grey
        } else {
            Color32::from_rgb(255, 255, 100)
        };
        let boss_galley = ui.painter().layout_no_wrap(
            boss.boss_name.clone(),
            egui::FontId::proportional(18.0),
            name_color,
        );
        ui.painter().galley(
            egui::pos2(x, center_y - boss_galley.rect.height() / 2.0),
            boss_galley.clone(),
            name_color,
        );
        x += boss_galley.rect.width() + 8.0;

        // Server | Realm location info
        let location_parts: Vec<&str> = [boss.server_name.as_deref(), boss.realm_name.as_deref()]
            .into_iter()
            .flatten()
            .collect();

        if !location_parts.is_empty() {
            let location_text = format!("| {}", location_parts.join(" "));
            let loc_color = if dimmed {
                expired_grey
            } else {
                Color32::from_rgb(150, 150, 150)
            };
            let location_galley = ui.painter().layout_no_wrap(
                location_text,
                egui::FontId::proportional(14.0),
                loc_color,
            );
            ui.painter().galley(
                egui::pos2(x, center_y - location_galley.rect.height() / 2.0),
                location_galley.clone(),
                loc_color,
            );
            x += location_galley.rect.width() + 8.0;
        }

        if let Some(elapsed) = discovery_elapsed {
            let stopped = boss
                .discovery
                .as_ref()
                .is_some_and(|d| d.stopped_elapsed.is_some());
            ui.painter().text(
                egui::pos2(x, center_y),
                egui::Align2::LEFT_CENTER,
                format!(
                    "{} ago{}",
                    Self::format_ago(elapsed),
                    if stopped { " (stopped)" } else { "" }
                ),
                egui::FontId::monospace(12.0),
                if dimmed { expired_grey } else { Color32::GRAY },
            );
            if !stopped && ui.is_rect_visible(row_rect) {
                ui.ctx()
                    .request_repaint_after(std::time::Duration::from_secs(1));
            }
        }

        // Clipboard callout preview, right-aligned green text (mirrors dungeon
        // entries). Shown only while the callout is still copyable; expired
        // callouts can no longer be posted so the preview is omitted.
        if callout_active {
            let callout_color = Color32::from_rgb(150, 230, 150);
            let preview = self.assemble_callout(
                &self.build_event_body(boss),
                boss.server_name.as_deref(),
                boss.realm_name.as_deref(),
                self.event_join_position,
            );
            ui.painter().text(
                egui::pos2(row_rect.right() - 10.0, center_y),
                egui::Align2::RIGHT_CENTER,
                format!("\u{1F4CB} {}", preview),
                egui::FontId::monospace(12.0),
                callout_color,
            );
        }

        // Inactive rows retain an explanatory tooltip without a copy action.
        if expired {
            row_response.hover_tip("Expired -- a newer wave has spawned in this realm");
        } else if dimmed {
            row_response.hover_tip(if defeated {
                "Instance was defeated"
            } else if previous_map {
                "No longer tracking this map"
            } else if boss.discovery.as_ref().is_some_and(|d| !d.packet_seen) {
                "Crystal information is stale: no realm-wide message for 5 minutes"
            } else {
                "Instance has not been reported by the server for 30 seconds"
            });
        } else {
            row_response.hover_tip("Click to copy callout");
        }

        ui.add_space(4.0);
        clicked
    }

    /// Format an elapsed duration as a compact "ago" string: `45s`, `1m26s`,
    /// `12m03s`. Minutes are shown with zero-padded seconds; under a minute
    /// shows just seconds.
    fn format_ago(elapsed: std::time::Duration) -> String {
        let total = elapsed.as_secs();
        let mins = total / 60;
        let secs = total % 60;
        if mins > 0 {
            format!("{}m{:02}s", mins, secs)
        } else {
            format!("{}s", secs)
        }
    }

    /// honoring the event name style, upcoming toggle, and user overrides. The
    /// Mysterious Crystal "cry" short name and all others come from the
    /// event-call table; unknown encounters fall back to their full name.
    fn build_event_body(&self, boss: &BossCallEntry) -> String {
        if let Some((veteran, wave)) = crate::panels::event_call::parse_alien_wave(&boss.boss_name)
        {
            return crate::panels::event_call::alien_wave_call_body(
                veteran,
                wave,
                &self.alien_adept_prefix,
                &self.alien_veteran_prefix,
                self.alien_wave4_boss,
            );
        }
        crate::panels::event_call::event_call_body(
            &boss.boss_name,
            self.event_name_style,
            self.event_add_upcoming,
            &self.event_name_overrides,
        )
    }

    /// Render a kick alert entry.
    /// Returns (player_name_to_copy, should_dismiss).
    fn render_kick_alert(
        &self,
        ui: &mut Ui,
        alert: &KickAlertEntry,
        shadcn: &Shadcn,
    ) -> (Option<String>, bool) {
        let mut name_to_copy = None;
        let mut dismiss = false;

        // Red background for alert
        let alert_bg = Color32::from_rgb(80, 20, 20);
        let alert_bg_hover = Color32::from_rgb(100, 30, 30);
        let alert_text_color = Color32::from_rgb(255, 100, 100);

        let row_height = 32.0;

        // Draw clickable row
        let (rect, response) = ui.allocate_exact_size(
            egui::vec2(ui.available_width(), row_height),
            egui::Sense::click(),
        );

        // Highlight on hover
        let bg = if response.hovered() {
            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
            alert_bg_hover
        } else {
            alert_bg
        };
        ui.painter().rect_filled(rect, 4.0, bg);

        // Handle click
        if response.clicked() {
            name_to_copy = Some(alert.player_name.clone());
        }

        // Draw content
        let text_pos = egui::pos2(rect.left() + 10.0, rect.center().y);

        // Timestamp (same style as loot entries - monospace size 12)
        let time_str = Self::format_timestamp(alert.timestamp);
        ui.painter().text(
            text_pos,
            egui::Align2::LEFT_CENTER,
            &time_str,
            egui::FontId::monospace(12.0),
            Color32::GRAY,
        );

        // Alert message (no emoji - they don't render well)
        let alert_text = if alert.is_join_request {
            format!("Banned player requesting to join: {}!", alert.player_name)
        } else {
            format!("Banned player in party: {}!", alert.player_name)
        };
        ui.painter().text(
            egui::pos2(rect.left() + 80.0, rect.center().y),
            egui::Align2::LEFT_CENTER,
            &alert_text,
            egui::FontId::proportional(14.0),
            alert_text_color,
        );

        // Right-click context menu for dismiss
        response.context_menu(|ui| {
            if shadcn.btn(ui, "Dismiss").clicked() {
                dismiss = true;
                ui.close();
            }
        });

        // Tooltip
        response.hover_tip("Click to copy /pkick command");

        ui.add_space(4.0);

        (name_to_copy, dismiss)
    }

    /// Render a watchlist alert entry. Returns `true` if dismissed.
    fn render_watch_alert(&self, ui: &mut Ui, alert: &WatchAlertEntry, shadcn: &Shadcn) -> bool {
        let mut dismiss = false;

        let alert_bg = Color32::from_rgb(75, 60, 18);
        let alert_text_color = Color32::from_rgb(255, 210, 80);
        let row_height = 32.0;

        let (rect, response) = ui.allocate_exact_size(
            egui::vec2(ui.available_width(), row_height),
            egui::Sense::click(),
        );

        ui.painter().rect_filled(rect, 4.0, alert_bg);

        let text_pos = egui::pos2(rect.left() + 10.0, rect.center().y);
        let time_str = Self::format_timestamp(alert.timestamp);
        ui.painter().text(
            text_pos,
            egui::Align2::LEFT_CENTER,
            &time_str,
            egui::FontId::monospace(12.0),
            Color32::GRAY,
        );

        let alert_text = if alert.is_join_request {
            format!("Watched player requesting to join: {}", alert.player_name)
        } else {
            format!("Watched player in party: {}", alert.player_name)
        };
        ui.painter().text(
            egui::pos2(rect.left() + 80.0, rect.center().y),
            egui::Align2::LEFT_CENTER,
            &alert_text,
            egui::FontId::proportional(14.0),
            alert_text_color,
        );

        response.context_menu(|ui| {
            if shadcn.btn(ui, "Dismiss").clicked() {
                dismiss = true;
                ui.close();
            }
        });

        ui.add_space(4.0);

        dismiss
    }

    /// Render a dust-full notification entry: red-outlined row with the dust
    /// sprite and an `<account> <type> dust is full!` message.
    fn render_dust_full_entry(
        &self,
        ui: &mut Ui,
        dust: &DustFullEntry,
        sprite_renderer: &mut SpriteRenderer,
    ) {
        let red = Color32::from_rgb(255, 100, 100);
        let sprite_size = 22.0;
        let row_height = 32.0;

        let (rect, _) = ui.allocate_exact_size(
            egui::vec2(ui.available_width(), row_height),
            egui::Sense::hover(),
        );

        // Red outline around the row.
        ui.painter().rect_stroke(
            rect.shrink(1.0),
            4.0,
            egui::Stroke::new(1.5_f32, red),
            egui::StrokeKind::Outside,
        );

        let center_y = rect.center().y;
        let mut x = rect.left() + 10.0;

        // Timestamp (same style as other entries).
        let time_str = Self::format_timestamp(dust.timestamp);
        ui.painter().text(
            egui::pos2(x, center_y),
            egui::Align2::LEFT_CENTER,
            &time_str,
            egui::FontId::monospace(12.0),
            Color32::GRAY,
        );
        x += 70.0;

        // Respective dust sprite.
        let sprite_rect = egui::Rect::from_center_size(
            egui::pos2(x + sprite_size / 2.0, center_y),
            egui::vec2(sprite_size, sprite_size),
        );
        sprite_renderer.draw_sprite_in_rect(ui, dust.dust_type.object_id(), sprite_rect);
        x += sprite_size + 8.0;

        // Message.
        let message = format!(
            "{} {} dust is full!",
            dust.account_label(),
            dust.dust_type.name()
        );
        ui.painter().text(
            egui::pos2(x, center_y),
            egui::Align2::LEFT_CENTER,
            &message,
            egui::FontId::proportional(14.0),
            red,
        );

        ui.add_space(4.0);
    }

    /// Render an exaltation gain entry: banner for incremental progress, stat
    /// potion + highlighted card for tier milestones (1/5..=5/5).
    fn render_exaltation_entry(
        &self,
        ui: &mut Ui,
        entry: &ExaltationEntry,
        sprite_renderer: &mut SpriteRenderer,
    ) {
        use super::exalt_view::exalt_colors;

        let (prefix, progress_text, delta_text, exalted) = entry.format_parts();
        let (bg, outline) = if exalted {
            (Color32::from_rgb(26, 46, 28), exalt_colors::GREEN)
        } else if entry.is_milestone {
            (
                Color32::from_rgb(52, 44, 20),
                Color32::from_rgb(225, 185, 70),
            )
        } else {
            (Color32::TRANSPARENT, exalt_colors::BLUE)
        };
        let row_height = 32.0;

        let (rect, _) = ui.allocate_exact_size(
            egui::vec2(ui.available_width(), row_height),
            egui::Sense::hover(),
        );

        ui.painter().rect_filled(rect, 4.0, bg);
        ui.painter().rect_stroke(
            rect.shrink(1.0),
            4.0,
            egui::Stroke::new(1.5_f32, outline),
            egui::StrokeKind::Outside,
        );

        let cy = rect.center().y;

        let time_str = Self::format_timestamp(entry.timestamp);
        ui.painter().text(
            egui::pos2(rect.left() + 10.0, cy),
            egui::Align2::LEFT_CENTER,
            &time_str,
            egui::FontId::monospace(12.0),
            Color32::GRAY,
        );

        let icon_size = 28.0;
        let icon_rect = egui::Rect::from_min_size(
            egui::pos2(rect.left() + 76.0, cy - icon_size / 2.0),
            egui::vec2(icon_size, icon_size),
        );
        let mut text_left = rect.left() + 80.0;
        if sprite_renderer.draw_outlined_sprite_in_rect_tinted(
            ui,
            entry.icon_item_id(),
            icon_rect,
            Color32::WHITE,
        ) {
            text_left = icon_rect.right() + 8.0;
        }

        let font = egui::FontId::proportional(16.0);
        let mut job = egui::text::LayoutJob::default();
        job.append(
            &format!("{prefix} "),
            0.0,
            egui::TextFormat {
                font_id: font.clone(),
                color: Color32::WHITE,
                ..Default::default()
            },
        );
        job.append(
            &format!("{progress_text} "),
            0.0,
            egui::TextFormat {
                font_id: font.clone(),
                color: if exalted {
                    exalt_colors::BLUE
                } else {
                    exalt_colors::GRAYTXT
                },
                ..Default::default()
            },
        );
        job.append(
            &delta_text,
            0.0,
            egui::TextFormat {
                font_id: font,
                color: exalt_colors::GREEN,
                ..Default::default()
            },
        );
        let galley = ui.painter().layout_job(job);
        let text_pos = egui::pos2(text_left, cy - galley.size().y * 0.5);
        ui.painter().galley(text_pos, galley, Color32::WHITE);

        ui.add_space(4.0);
    }

    /// Render the pinned end-of-cycle warnings: the automatic daily
    /// login calendar warning plus optional battlepass and season warnings, each
    /// shown only on the final day before their 00:00 UTC reset.
    fn render_pinned_warnings(
        &self,
        ui: &mut Ui,
        sprite_renderer: &mut SpriteRenderer,
        shadcn: &Shadcn,
    ) {
        use realmhound_core::season;
        use std::time::Duration as StdDuration;

        let now = Utc::now();
        let mut rendered_any = false;
        // Earliest time (as a std Duration from now) at which the displayed set
        // of warnings could change, so we can schedule a repaint even while
        // idle. egui is demand-driven, so without this an app sitting idle just
        // outside the 24h window would never wake up to show the warning.
        let mut next_wake: Option<StdDuration> = None;

        // Compute the next wake for a given future target: at the next whole
        // minute while inside the window (to tick the countdown), else at the
        // instant the 24h window opens.
        let mut consider_wake = |target: chrono::DateTime<Utc>| {
            if let Some(rem) = season::remaining(now, target) {
                let secs = if season::within_final_window(now, target, 24) {
                    60 - now.timestamp().rem_euclid(60)
                } else {
                    (rem - chrono::Duration::hours(24)).num_seconds().max(1)
                } as u64;
                let candidate = StdDuration::from_secs(secs.max(1));
                next_wake = Some(next_wake.map_or(candidate, |cur| cur.min(candidate)));
            }
        };

        // Uniform 3px margins between the top separator, each pinned row, and the
        // bottom separator. Zero the container's vertical item
        // spacing so the only gaps are the explicit 3px added before each row.
        let prev_item_spacing_y = ui.spacing().item_spacing.y;
        ui.spacing_mut().item_spacing.y = 0.0;

        // 1. Daily login calendar (fully automatic: last day of the month).
        if self.season_warnings.daily_calendar_enabled {
            let target = season::daily_calendar_end(now);
            consider_wake(target);
            if let Some(rem) = season::remaining(now, target) {
                if season::within_final_window(now, target, 24) {
                    let text = format!(
                        "Daily Login Calendar ends in {}! Don't forget to claim your items",
                        season::format_remaining(rem)
                    );
                    ui.add_space(3.0);
                    self.render_pinned_warning_row(ui, sprite_renderer, &text, PinnedTooltip::None);
                    rendered_any = true;
                }
            }
        }

        // 2. Battlepass (uses the configured shared/override reset).
        if self.season_warnings.battlepass_enabled {
            if let Some(target) = self.battlepass_reset {
                consider_wake(target);
                if let Some(rem) = season::remaining(now, target) {
                    if season::within_final_window(now, target, 24) {
                        let name = if self.battlepass_name.trim().is_empty() {
                            "Battlepass".to_string()
                        } else {
                            self.battlepass_name.clone()
                        };
                        let text = format!(
                            "{} ends in {}! Don't forget to claim your items",
                            name,
                            season::format_remaining(rem)
                        );
                        ui.add_space(3.0);
                        self.render_pinned_warning_row(
                            ui,
                            sprite_renderer,
                            &text,
                            PinnedTooltip::None,
                        );
                        rendered_any = true;
                    }
                }
            }
        }

        // 3. Season (with a hover tooltip listing the seasonal storage transfer rules).
        if self.season_warnings.season_enabled {
            if let Some(target) = self.season_reset {
                consider_wake(target);
                if let Some(rem) = season::remaining(now, target) {
                    if season::within_final_window(now, target, 24) {
                        let name = if self.season_name.trim().is_empty() {
                            "Season".to_string()
                        } else {
                            self.season_name.clone()
                        };
                        let text = format!(
                            "{} ends in {}! Don't forget to organize your seasonal storage",
                            name,
                            season::format_remaining(rem)
                        );
                        ui.add_space(3.0);
                        self.render_pinned_warning_row(
                            ui,
                            sprite_renderer,
                            &text,
                            PinnedTooltip::SeasonTransfer,
                        );
                        rendered_any = true;
                    }
                }
            }
        }

        if rendered_any {
            ui.add_space(3.0);
            shadcn.full_width_separator(ui);
        }
        ui.spacing_mut().item_spacing.y = prev_item_spacing_y;

        if let Some(wake) = next_wake {
            ui.ctx().request_repaint_after(wake);
        }
    }

    /// Render one pinned warning row with an orange outline and warning glyph.
    fn render_pinned_warning_row(
        &self,
        ui: &mut Ui,
        sprite_renderer: &mut SpriteRenderer,
        text: &str,
        tooltip: PinnedTooltip,
    ) {
        let outline_color = Color32::from_rgb(225, 160, 50);
        let text_color = Color32::from_rgb(255, 190, 70);
        let row_height = 32.0;

        let (rect, response) = ui.allocate_exact_size(
            egui::vec2(ui.available_width(), row_height),
            egui::Sense::hover(),
        );

        ui.painter().rect_stroke(
            rect.shrink(1.0),
            4.0,
            egui::Stroke::new(1.5_f32, outline_color),
            egui::StrokeKind::Outside,
        );

        let center_y = rect.center().y;
        let mut x = rect.left() + 10.0;

        ui.painter().text(
            egui::pos2(x, center_y),
            egui::Align2::LEFT_CENTER,
            "⚠",
            egui::FontId::proportional(16.0),
            outline_color,
        );
        x += 24.0;

        ui.painter().text(
            egui::pos2(x, center_y),
            egui::Align2::LEFT_CENTER,
            text,
            egui::FontId::proportional(14.0),
            text_color,
        );

        match tooltip {
            PinnedTooltip::None => {}
            PinnedTooltip::SeasonTransfer => {
                response.hover_tip_ui(|ui| {
                    Self::render_season_transfer_tooltip(ui, sprite_renderer);
                });
            }
        }
    }

    /// Rich hover for the season warning: what happens to each seasonal storage
    /// container when a season ends. Sources are grouped as bulleted lists joined
    /// by a bracket to their shared destination, with a game icon before every
    /// container and names colour-coded (green = seasonal, yellow = regular) so
    /// the transfer rules read at a glance.
    fn render_season_transfer_tooltip(ui: &mut Ui, sr: &mut SpriteRenderer) {
        use crate::ui_colors::{REGULAR_COLOR, SEASONAL_COLOR};
        const RED: Color32 = Color32::from_rgb(235, 90, 90);
        const WHITE: Color32 = Color32::from_rgb(230, 230, 230);
        const BRACKET: Color32 = Color32::from_rgb(190, 190, 190);

        // Container object types (from ObjectID.list).
        const SEASONAL_VAULT: i32 = 0x32b;
        const MATERIALS_CHEST: i32 = 0x46f;
        const PET_INVENTORIES: i32 = 0x753;
        const SEASONAL_SPOILS: i32 = 0x2944;
        const GIFT_CHEST: i32 = 0x744;
        const POTION_RACK: i32 = 0xa112;
        const REGULAR_FORGE: i32 = 0x7e96;
        const ROW_H: f32 = 20.0;

        fn icon(ui: &mut Ui, sr: &mut SpriteRenderer, id: i32) {
            let (rect, _) = ui.allocate_exact_size(egui::vec2(18.0, 18.0), egui::Sense::hover());
            sr.draw_sprite_in_rect(ui, id, rect);
        }
        fn emb(ui: &mut Ui, sr: &mut SpriteRenderer, ic: EmbeddedIcon) {
            let (rect, _) = ui.allocate_exact_size(egui::vec2(18.0, 18.0), egui::Sense::hover());
            sr.draw_embedded_icon(ui, ic, rect);
        }
        fn word(ui: &mut Ui, s: &str, c: Color32) {
            ui.label(RichText::new(s).color(c));
        }
        fn bullet(ui: &mut Ui, sr: &mut SpriteRenderer, id: i32, name: &str, c: Color32) {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 4.0;
                word(ui, "•", WHITE);
                icon(ui, sr, id);
                word(ui, name, c);
            });
        }
        // A left-facing bracket spanning `height`, signifying the bulleted group
        // to its left all transfers to the destination on its right.
        fn bracket(ui: &mut Ui, height: f32) {
            let (r, _) = ui.allocate_exact_size(egui::vec2(12.0, height), egui::Sense::hover());
            let cx = r.center().x;
            let (top, bot, mid) = (r.top() + 2.0, r.bottom() - 2.0, r.center().y);
            let p = ui.painter();
            let s = egui::Stroke::new(1.5_f32, BRACKET);
            p.line_segment([egui::pos2(cx, top), egui::pos2(cx, bot)], s);
            p.line_segment([egui::pos2(cx, top), egui::pos2(cx - 5.0, top)], s);
            p.line_segment([egui::pos2(cx, bot), egui::pos2(cx - 5.0, bot)], s);
            p.line_segment([egui::pos2(cx, mid), egui::pos2(cx + 5.0, mid)], s);
        }

        ui.set_max_width(480.0);
        ui.vertical(|ui| {
            word(ui, "When the season ends:", WHITE);
            ui.add_space(4.0);

            egui::Grid::new("season_transfer_grid")
                .spacing([6.0, 12.0])
                .show(ui, |ui| {
                    // Seasonal Vault / Materials Chest / Pet Inventories -> Seasonal Spoils.
                    let lh = ui
                        .vertical(|ui| {
                            bullet(ui, sr, SEASONAL_VAULT, "Seasonal Vault", SEASONAL_COLOR);
                            bullet(ui, sr, MATERIALS_CHEST, "Materials Chest", SEASONAL_COLOR);
                            bullet(ui, sr, PET_INVENTORIES, "Pet Inventories", SEASONAL_COLOR);
                        })
                        .response
                        .rect
                        .height();
                    bracket(ui, lh);
                    ui.vertical(|ui| {
                        ui.add_space(((lh - ROW_H) / 2.0).max(0.0));
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 4.0;
                            word(ui, "→", WHITE);
                            icon(ui, sr, SEASONAL_SPOILS);
                            word(ui, "Seasonal Spoils", REGULAR_COLOR);
                            word(ui, "Chest", WHITE);
                        });
                    });
                    ui.end_row();

                    // Seasonal Gift Chest / Potion Rack -> Regular Gift Chest.
                    let lh = ui
                        .vertical(|ui| {
                            bullet(ui, sr, GIFT_CHEST, "Seasonal Gift Chest", SEASONAL_COLOR);
                            bullet(ui, sr, POTION_RACK, "Potion Rack", SEASONAL_COLOR);
                        })
                        .response
                        .rect
                        .height();
                    bracket(ui, lh);
                    ui.vertical(|ui| {
                        ui.add_space(((lh - ROW_H) / 2.0).max(0.0));
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 4.0;
                            word(ui, "→", WHITE);
                            icon(ui, sr, GIFT_CHEST);
                            word(ui, "Regular Gift Chest", REGULAR_COLOR);
                        });
                    });
                    ui.end_row();

                    // Dismantled Seasonal Forge materials -> Regular Forge materials.
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 3.0;
                        emb(ui, sr, EmbeddedIcon::ForgeMythical);
                        emb(ui, sr, EmbeddedIcon::ForgeLegendary);
                        emb(ui, sr, EmbeddedIcon::ForgeRare);
                        emb(ui, sr, EmbeddedIcon::ForgeCommon);
                        word(ui, "Seasonal Forge", SEASONAL_COLOR);
                        word(ui, "materials", WHITE);
                    });
                    ui.label("");
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 4.0;
                        word(ui, "→", WHITE);
                        icon(ui, sr, REGULAR_FORGE);
                        word(ui, "Regular Forge", REGULAR_COLOR);
                        word(ui, "materials", WHITE);
                    });
                    ui.end_row();

                    // Seasonal dust does NOT transfer.
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 3.0;
                        icon(ui, sr, DustType::Green.object_id());
                        icon(ui, sr, DustType::Red.object_id());
                        icon(ui, sr, DustType::Purple.object_id());
                        word(ui, "Seasonal dust", SEASONAL_COLOR);
                        word(ui, "does", WHITE);
                        word(ui, "NOT transfer", RED);
                    });
                    ui.label("");
                    word(ui, "- spend it before the season ends", WHITE);
                    ui.end_row();
                });
        });
    }

    fn render_warning_entry(&self, ui: &mut Ui, warning: &WarningEntry) -> bool {
        let (outline_color, text_color) = match warning.severity {
            WarningSeverity::Orange => (
                Color32::from_rgb(225, 160, 50),
                Color32::from_rgb(255, 190, 70),
            ),
            WarningSeverity::Red => (
                Color32::from_rgb(215, 75, 75),
                Color32::from_rgb(255, 100, 100),
            ),
        };
        let row_height = 32.0;

        let sense = if warning.copyable {
            egui::Sense::click()
        } else {
            egui::Sense::hover()
        };
        let (rect, response) =
            ui.allocate_exact_size(egui::vec2(ui.available_width(), row_height), sense);

        // Colored outline around the row.
        ui.painter().rect_stroke(
            rect.shrink(1.0),
            4.0,
            egui::Stroke::new(1.5_f32, outline_color),
            egui::StrokeKind::Outside,
        );

        let center_y = rect.center().y;
        let mut x = rect.left() + 10.0;

        // Timestamp.
        let time_str = Self::format_timestamp(warning.timestamp);
        ui.painter().text(
            egui::pos2(x, center_y),
            egui::Align2::LEFT_CENTER,
            &time_str,
            egui::FontId::monospace(12.0),
            Color32::GRAY,
        );
        x += 70.0;

        // Warning text.
        ui.painter().text(
            egui::pos2(x, center_y),
            egui::Align2::LEFT_CENTER,
            &warning.text,
            egui::FontId::proportional(14.0),
            text_color,
        );

        // Tooltip for copyable entries.
        if warning.copyable {
            response.clone().hover_tip("Click to copy");
        }

        ui.add_space(4.0);

        warning.copyable && response.clicked()
    }

    /// Render a `/who` roster summary row. Returns `true` when the
    /// row is clicked (caller copies the names, one per line).
    fn render_who_roster_entry(&self, ui: &mut Ui, roster: &WhoRosterEntry) -> bool {
        let outline_color = Color32::from_rgb(120, 180, 120);
        let text_color = Color32::from_rgb(170, 220, 170);
        let row_height = 32.0;

        let (rect, response) = ui.allocate_exact_size(
            egui::vec2(ui.available_width(), row_height),
            egui::Sense::click(),
        );

        if response.hovered() {
            ui.painter().rect_filled(
                rect,
                4.0,
                Color32::from_rgba_unmultiplied(120, 200, 120, 12),
            );
            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        }

        ui.painter().rect_stroke(
            rect.shrink(1.0),
            4.0,
            egui::Stroke::new(1.5_f32, outline_color),
            egui::StrokeKind::Outside,
        );

        let center_y = rect.center().y;
        let mut x = rect.left() + 10.0;

        let time_str = Self::format_timestamp(roster.timestamp);
        ui.painter().text(
            egui::pos2(x, center_y),
            egui::Align2::LEFT_CENTER,
            &time_str,
            egui::FontId::monospace(12.0),
            Color32::GRAY,
        );
        x += 70.0;

        let label = format!("/who - {} players (click to copy)", roster.names.len());
        ui.painter().text(
            egui::pos2(x, center_y),
            egui::Align2::LEFT_CENTER,
            &label,
            egui::FontId::proportional(14.0),
            text_color,
        );

        response.clone().hover_tip("Click to copy player names");
        ui.add_space(4.0);

        response.clicked()
    }

    /// Render a direct-message entry with cyan outline.
    /// Returns the user action: left-click copies `/t SenderName`, right-click
    /// opens a context menu with "View Chat with SenderName".
    fn render_dm_entry(
        &self,
        ui: &mut Ui,
        dm: &DmEntry,
        sprite_renderer: &mut SpriteRenderer,
    ) -> DmAction {
        let dm_color = ChatType::Whisper.color();
        let preview_color = Color32::from_rgb(160, 220, 255);
        let row_height = 32.0;
        let mut action = DmAction::None;

        let (rect, response) = ui.allocate_exact_size(
            egui::vec2(ui.available_width(), row_height),
            egui::Sense::click(),
        );

        // Hover highlight
        if response.hovered() {
            ui.painter().rect_filled(
                rect,
                4.0,
                Color32::from_rgba_unmultiplied(100, 200, 255, 12),
            );
            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        }

        // Left click -> copy /t SenderName
        if response.clicked() {
            action = DmAction::CopyReply(dm.sender.clone());
        }

        // Right-click context menu -> View Chat
        response.context_menu(|ui| {
            let label = format!("View Chat with {}", dm.sender);
            if ui.button(label).clicked() {
                action = DmAction::ViewChat(dm.sender.clone());
                ui.close();
            }
        });

        let center_y = rect.center().y;
        let mut x = rect.left() + 10.0;

        // Timestamp
        let time_str = Self::format_timestamp(dm.timestamp);
        ui.painter().text(
            egui::pos2(x, center_y),
            egui::Align2::LEFT_CENTER,
            &time_str,
            egui::FontId::monospace(12.0),
            Color32::GRAY,
        );
        x += 70.0;

        // "sender: " prefix
        let prefix = format!("{}: ", dm.sender);
        let prefix_galley =
            ui.painter()
                .layout_no_wrap(prefix, egui::FontId::proportional(14.0), dm_color);
        ui.painter().galley(
            egui::pos2(x, center_y - prefix_galley.rect.height() / 2.0),
            prefix_galley.clone(),
            dm_color,
        );
        x += prefix_galley.rect.width();

        // Message body with inline emotes
        let max_x = rect.right() - 10.0;
        if emotes::has_emote_tags(&dm.text) {
            let segments = emotes::parse_segments(&dm.text);
            let asset_manager = realmhound_core::assets::get_asset_manager();
            let sprite_size = emotes::EMOTE_SPRITE_SIZE;

            for segment in segments {
                if x >= max_x {
                    break;
                }
                match segment {
                    EmoteSegment::Text(t) if !t.is_empty() => {
                        let available = max_x - x;
                        let galley = ui.painter().layout(
                            t.to_string(),
                            egui::FontId::proportional(14.0),
                            dm_color,
                            available,
                        );
                        ui.painter().galley(
                            egui::pos2(x, center_y - galley.rect.height() / 2.0),
                            galley.clone(),
                            dm_color,
                        );
                        x += galley.rect.width();
                    }
                    EmoteSegment::Emote(name) => {
                        let object_id = emotes::resolve_emote_id(asset_manager, name);

                        if let Some(id) = object_id {
                            x += EMOTE_PADDING;
                            let sprite_rect = egui::Rect::from_center_size(
                                egui::pos2(x + sprite_size / 2.0, center_y),
                                egui::vec2(sprite_size, sprite_size),
                            );
                            if !sprite_renderer.draw_sprite_in_rect(ui, id, sprite_rect) {
                                let fallback = emotes::fallback_text(name);
                                let available = max_x - x;
                                let galley = ui.painter().layout(
                                    fallback,
                                    egui::FontId::proportional(14.0),
                                    dm_color,
                                    available,
                                );
                                ui.painter().galley(
                                    egui::pos2(x, center_y - galley.rect.height() / 2.0),
                                    galley.clone(),
                                    dm_color,
                                );
                                x += galley.rect.width();
                            } else {
                                x += sprite_size + EMOTE_PADDING;
                            }
                        } else {
                            let fallback = emotes::fallback_text(name);
                            let available = max_x - x;
                            let galley = ui.painter().layout(
                                fallback,
                                egui::FontId::proportional(14.0),
                                dm_color,
                                available,
                            );
                            ui.painter().galley(
                                egui::pos2(x, center_y - galley.rect.height() / 2.0),
                                galley.clone(),
                                dm_color,
                            );
                            x += galley.rect.width();
                        }
                    }
                    _ => {}
                }
            }
        } else {
            let available = (max_x - x).max(0.0);
            if available > 0.0 {
                let text_galley = ui.painter().layout(
                    dm.text.clone(),
                    egui::FontId::proportional(14.0),
                    dm_color,
                    available,
                );
                ui.painter().galley(
                    egui::pos2(x, center_y - text_galley.rect.height() / 2.0),
                    text_galley,
                    dm_color,
                );
            }
        }

        // Tooltip: show what will be copied
        let copy_preview = format!("/t {} ", dm.sender);
        response.hover_tip(
            RichText::new(format!("Click to copy: {}", copy_preview)).color(preview_color),
        );

        ui.add_space(4.0);
        action
    }

    /// Render a public key-pop entry: the dungeon key sprite, dungeon name, and
    /// "Opened by <player>". Observed (not entered) events stay clickable and
    /// never expire; clicking copies a "Thanks <opener> for the key!" callout.
    /// Returns true when clicked.
    fn render_key_pop_entry(
        &self,
        ui: &mut Ui,
        keypop: &KeyPopEntry,
        sprite_renderer: &mut SpriteRenderer,
    ) -> bool {
        let clickable = keypop.thankable;
        // Self-opened keys have no one to thank, so the row is inert (no copy).
        let callout = keypop.callout(&self.key_pop_thanks);
        let row_height = 32.0;

        let (rect, response) = ui.allocate_exact_size(
            egui::vec2(ui.available_width(), row_height),
            if clickable {
                egui::Sense::click()
            } else {
                egui::Sense::hover()
            },
        );

        // Subtle blue fill + outline, matching an active dungeon row.
        ui.painter()
            .rect_filled(rect, 4.0, Color32::from_rgb(28, 36, 48));
        ui.painter().rect_stroke(
            rect,
            4.0,
            egui::Stroke::new(1.5_f32, Color32::from_rgb(70, 120, 190)),
            egui::StrokeKind::Outside,
        );
        if clickable && response.hovered() {
            ui.painter().rect_filled(
                rect,
                4.0,
                Color32::from_rgba_unmultiplied(100, 160, 230, 16),
            );
            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        }

        let name_color = Color32::WHITE;
        let opener_color = Color32::from_rgb(150, 230, 150);
        let cy = rect.center().y;

        // Timestamp.
        let time_str = Self::format_timestamp(keypop.timestamp);
        ui.painter().text(
            egui::pos2(rect.left() + 10.0, cy),
            egui::Align2::LEFT_CENTER,
            &time_str,
            egui::FontId::monospace(12.0),
            Color32::GRAY,
        );

        // Dungeon key sprite.
        let mut text_left = rect.left() + 80.0;
        let icon_size = 28.0;
        let icon_rect = egui::Rect::from_min_size(
            egui::pos2(rect.left() + 76.0, cy - icon_size / 2.0),
            egui::vec2(icon_size, icon_size),
        );
        if sprite_renderer.draw_outlined_sprite_in_rect_tinted(
            ui,
            keypop.key_id,
            icon_rect,
            Color32::WHITE,
        ) {
            text_left = icon_rect.right() + 8.0;
        }

        // Dungeon name.
        let name = if keypop.dungeon_name.is_empty() {
            "Dungeon".to_string()
        } else {
            keypop.dungeon_name.clone()
        };
        let name_font = egui::FontId::proportional(16.0);
        let name_galley = ui.painter().layout_no_wrap(name, name_font, name_color);
        let name_width = name_galley.size().x;
        ui.painter().galley(
            egui::pos2(text_left, cy - name_galley.size().y / 2.0),
            name_galley,
            name_color,
        );

        // "Opened by <player>".
        let opener_text = format!("Opened by {}", keypop.opener);
        let opener_galley = ui.painter().layout_no_wrap(
            opener_text,
            egui::FontId::proportional(14.0),
            opener_color,
        );
        let opener_width = opener_galley.size().x;
        ui.painter().galley(
            egui::pos2(
                text_left + name_width + 12.0,
                cy - opener_galley.size().y / 2.0,
            ),
            opener_galley,
            opener_color,
        );

        if let Some(callout) = &callout {
            // Right-aligned green preview, mirroring the dungeon/boss callouts.
            let content_right = text_left + name_width + 12.0 + opener_width;
            let preview_right = rect.right() - 10.0;
            let avail = (preview_right - content_right - 20.0).max(0.0);
            if avail > 24.0 {
                let preview = Self::ellipsize_to_width(&format!("\u{1F4CB} {callout}"), avail);
                ui.painter().text(
                    egui::pos2(preview_right, cy),
                    egui::Align2::RIGHT_CENTER,
                    preview,
                    egui::FontId::monospace(12.0),
                    CALLOUT_PREVIEW_COLOR,
                );
            }
            response
                .clone()
                .hover_tip(format!("Click to copy: {}", callout));
        }
        ui.add_space(4.0);
        clickable && response.clicked()
    }

    /// Truncate `text` to fit `width` at the 12 px monospace preview size,
    /// appending an ellipsis when it had to be cut.
    fn ellipsize_to_width(text: &str, width: f32) -> String {
        const CHAR_WIDTH: f32 = 7.2;
        let max_chars = (width / CHAR_WIDTH).floor().max(0.0) as usize;
        if text.chars().count() <= max_chars {
            return text.to_string();
        }
        let keep = max_chars.saturating_sub(1);
        let mut out: String = text.chars().take(keep).collect();
        out.push('…');
        out
    }

    /// Render a special area-unlock entry: for each contribution draw the popped
    /// item's sprite next to its popper, prefixed by the title. Stays clickable
    /// and copyable indefinitely when there is a thanks callout; entries with no
    /// callout (the local player was the opener) are inert. Returns true when a
    /// copyable row is clicked.
    fn render_area_unlock_entry(
        &self,
        ui: &mut Ui,
        unlock: &AreaUnlockEntry,
        sprite_renderer: &mut SpriteRenderer,
    ) -> bool {
        let callout = self.area_unlock_callout(unlock);
        let clickable = unlock.has_thanks();
        let row_height = 32.0;

        let sense = if clickable {
            egui::Sense::click()
        } else {
            egui::Sense::hover()
        };
        let (rect, response) =
            ui.allocate_exact_size(egui::vec2(ui.available_width(), row_height), sense);

        if clickable {
            ui.painter()
                .rect_filled(rect, 4.0, Color32::from_rgb(40, 34, 20));
            ui.painter().rect_stroke(
                rect,
                4.0,
                egui::Stroke::new(1.5_f32, Color32::from_rgb(210, 170, 70)),
                egui::StrokeKind::Outside,
            );
            if response.hovered() {
                ui.painter().rect_filled(
                    rect,
                    4.0,
                    Color32::from_rgba_unmultiplied(230, 190, 90, 16),
                );
                ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
            }
        }

        let inert_grey = Color32::from_gray(120);
        let title_color = if clickable {
            Color32::WHITE
        } else {
            inert_grey
        };
        let popper_color = if clickable {
            Color32::from_rgb(150, 230, 150)
        } else {
            inert_grey
        };
        let tint = if clickable {
            Color32::WHITE
        } else {
            Color32::from_gray(110)
        };
        let cy = rect.center().y;

        // Timestamp.
        let time_str = Self::format_timestamp(unlock.timestamp);
        ui.painter().text(
            egui::pos2(rect.left() + 10.0, cy),
            egui::Align2::LEFT_CENTER,
            &time_str,
            egui::FontId::monospace(12.0),
            Color32::GRAY,
        );

        // Title.
        let mut x = rect.left() + 80.0;
        let title_font = egui::FontId::proportional(15.0);
        let title_galley =
            ui.painter()
                .layout_no_wrap(unlock.title.clone(), title_font, title_color);
        let title_w = title_galley.size().x;
        ui.painter().galley(
            egui::pos2(x, cy - title_galley.size().y / 2.0),
            title_galley,
            title_color,
        );
        x += title_w + 12.0;

        // Each contribution: item sprite then popper name.
        let icon_size = 24.0;
        for (item_id, popper) in &unlock.contributions {
            let icon_rect = egui::Rect::from_min_size(
                egui::pos2(x, cy - icon_size / 2.0),
                egui::vec2(icon_size, icon_size),
            );
            if sprite_renderer.draw_outlined_sprite_in_rect_tinted(ui, *item_id, icon_rect, tint) {
                x = icon_rect.right() + 4.0;
            }
            let popper_font = egui::FontId::proportional(14.0);
            let popper_galley =
                ui.painter()
                    .layout_no_wrap(popper.clone(), popper_font, popper_color);
            let popper_w = popper_galley.size().x;
            ui.painter().galley(
                egui::pos2(x, cy - popper_galley.size().y / 2.0),
                popper_galley,
                popper_color,
            );
            x += popper_w + 14.0;
        }

        if let Some(callout) = &callout {
            // Right-aligned green preview, mirroring the dungeon/boss callouts.
            let preview_right = rect.right() - 10.0;
            let avail = (preview_right - x - 20.0).max(0.0);
            if avail > 24.0 {
                let preview = Self::ellipsize_to_width(&format!("\u{1F4CB} {callout}"), avail);
                ui.painter().text(
                    egui::pos2(preview_right, cy),
                    egui::Align2::RIGHT_CENTER,
                    preview,
                    egui::FontId::monospace(12.0),
                    CALLOUT_PREVIEW_COLOR,
                );
            }
            response
                .clone()
                .hover_tip(format!("Click to copy: {}", callout));
        }
        ui.add_space(4.0);
        clickable && response.clicked()
    }

    /// Text color for a modifier name by its danger category.
    fn danger_color(danger: ModDanger) -> Color32 {
        match danger {
            ModDanger::Red => Color32::from_rgb(235, 90, 90),
            ModDanger::Orange => Color32::from_rgb(240, 160, 70),
            ModDanger::Golden => Color32::from_rgb(240, 205, 90),
            ModDanger::Purple => Color32::from_rgb(195, 130, 240),
            ModDanger::Blue => Color32::from_rgb(110, 180, 255),
            ModDanger::White => Color32::from_rgb(225, 225, 225),
        }
    }

    /// Leading glyph for a modifier's in-game type: gift for Reward,
    /// diamond for Unique, spark for Special, none for Normal. Used as a fallback
    /// when the embedded type icon fails to load.
    fn mod_type_glyph(mod_type: ModType) -> Option<&'static str> {
        modifier_chips::mod_type_glyph(mod_type)
    }

    /// Embedded type icon for a modifier's in-game type. `None` for
    /// Normal mods (no icon). Shared with Combat History.
    fn mod_type_icon(mod_type: ModType) -> Option<EmbeddedIcon> {
        modifier_chips::mod_type_icon(mod_type)
    }

    /// Embedded grade-badge icon for a grade string. An absent or
    /// unrecognized grade maps to the "no grade" badge.
    fn grade_icon(grade: Option<&str>) -> EmbeddedIcon {
        match grade
            .and_then(|g| g.chars().next())
            .map(|c| c.to_ascii_uppercase())
        {
            Some('S') => EmbeddedIcon::GradeS,
            Some('A') => EmbeddedIcon::GradeA,
            Some('B') => EmbeddedIcon::GradeB,
            Some('C') => EmbeddedIcon::GradeC,
            Some('D') => EmbeddedIcon::GradeD,
            _ => EmbeddedIcon::GradeNo,
        }
    }

    /// Render a dungeon-entered entry.
    ///
    /// Returns the clipboard callout to copy when the row is clicked (and the
    /// dungeon has a callout), else `None`.
    fn render_dungeon_entry(
        &self,
        ui: &mut Ui,
        dungeon: &DungeonEntry,
        sprite_renderer: &mut SpriteRenderer,
        now: std::time::Instant,
    ) -> Option<String> {
        let remaining = dungeon.remaining(now);
        let expired = remaining.is_zero();
        // A callout can only be copied while the dungeon is still joinable.
        let callout_active = dungeon.callout.is_some() && !expired;

        // Background fill + outline stroke encode the callout's overall danger:
        // gold for Dimitus, red for dangerous mods, blue otherwise.
        // Once expired the row drops its outline and background entirely.
        let (bg, outline_stroke) = if expired {
            (Color32::TRANSPARENT, Color32::TRANSPARENT)
        } else {
            match dungeon.outline {
                OutlineKind::Golden => (
                    Color32::from_rgb(52, 44, 20),
                    Color32::from_rgb(225, 185, 70),
                ),
                OutlineKind::Red => (
                    Color32::from_rgb(52, 28, 32),
                    Color32::from_rgb(215, 75, 75),
                ),
                OutlineKind::Blue => (
                    Color32::from_rgb(28, 36, 48),
                    Color32::from_rgb(70, 120, 190),
                ),
            }
        };
        // Expired rows grey out every text element; active rows keep white name
        // and reward text.
        let expired_grey = INACTIVE_CALLOUT_TEXT;
        let name_color = if expired {
            expired_grey
        } else {
            Color32::WHITE
        };
        let loot_color = name_color;
        let dust_color = name_color;
        let xp_color = name_color;
        let callout_color = Color32::from_rgb(150, 230, 150);

        let has_mods = !dungeon.mods.is_empty();
        let row_height = if has_mods { 46.0 } else { 32.0 };
        // Clickable only while there is a callout still within its join window.
        let sense = if callout_active {
            egui::Sense::click()
        } else {
            egui::Sense::hover()
        };
        let (rect, response) =
            ui.allocate_exact_size(egui::vec2(ui.available_width(), row_height), sense);
        ui.painter().rect_filled(rect, 4.0, bg);
        ui.painter().rect_stroke(
            rect,
            4.0,
            egui::Stroke::new(1.5_f32, outline_stroke),
            egui::StrokeKind::Outside,
        );

        // Keep the countdown ticking even when not capturing, but only for rows
        // that are actually on screen so off-screen entries don't force repaints.
        // During the 30s join countdown pie, keep 100ms for smooth pie updates;
        // once expired, only the whole-second run timer ticks, so sleep until
        // the next whole-second boundary (cuts repaints by ~10x during runs).
        let timer_running = dungeon.frozen_elapsed_ms.is_none();
        if ui.is_rect_visible(rect) {
            if !expired {
                ui.ctx()
                    .request_repaint_after(std::time::Duration::from_millis(100));
            } else if timer_running {
                let run_elapsed = dungeon.run_elapsed(now);
                let rem_ms = 1000u64.saturating_sub(u64::from(run_elapsed.subsec_millis()));
                ui.ctx()
                    .request_repaint_after(std::time::Duration::from_millis(
                        rem_ms.clamp(16, 1000),
                    ));
            }
        }

        let clicked = Self::callout_row_clicked(ui, &response, callout_active);

        // The left block (timestamp, portal, name, grade, timer) sits on the
        // row's vertical center. The right block stacks reward stats above the
        // modifier line.
        let cy = rect.center().y;
        let stats_y = if has_mods { rect.top() + 13.0 } else { cy };

        // Timestamp.
        let time_str = Self::format_timestamp(dungeon.timestamp);
        ui.painter().text(
            egui::pos2(rect.left() + 10.0, cy),
            egui::Align2::LEFT_CENTER,
            &time_str,
            egui::FontId::monospace(12.0),
            Color32::GRAY,
        );

        // Portal sprite. Falls back to the Dimitus sprite when the portal id is
        // unknown, so the entry still has a recognizable icon.
        let mut text_left = rect.left() + 80.0;
        let icon_id = dungeon.portal_id.or_else(|| {
            if dungeon.is_dimitus {
                Some(DIMITUS_OBJECT_ID)
            } else {
                None
            }
        });
        if let Some(id) = icon_id {
            let icon_size = 28.0;
            let icon_rect = egui::Rect::from_min_size(
                egui::pos2(rect.left() + 76.0, cy - icon_size / 2.0),
                egui::vec2(icon_size, icon_size),
            );
            let tint = if expired {
                INACTIVE_CALLOUT_SPRITE
            } else {
                Color32::WHITE
            };
            if sprite_renderer.draw_outlined_sprite_in_rect_tinted(ui, id, icon_rect, tint) {
                text_left = icon_rect.right() + 8.0;
            }
        }

        // Dungeon name, measured so the grade icon and timer follow it.
        let name_text = format!("Entered {}", dungeon.dungeon_name);
        let name_font = egui::FontId::proportional(18.0);
        let name_galley = ui
            .painter()
            .layout_no_wrap(name_text, name_font, name_color);
        let name_width = name_galley.size().x;
        ui.painter().galley(
            egui::pos2(text_left, cy - name_galley.size().y / 2.0),
            name_galley,
            name_color,
        );

        let bonus_font = egui::FontId::proportional(13.0);
        let mut cursor = text_left + name_width + 10.0;

        // Grade badge with its letter drawn inside.
        cursor = self.draw_grade_icon(
            ui,
            sprite_renderer,
            cursor,
            cy,
            dungeon.grade.as_deref(),
            expired,
        ) + 8.0;

        // Join countdown, sized like the portal. Its slot is always reserved so
        // the right block keeps its position once the timer expires.
        let timer_size = 28.0;
        if !expired {
            let radius = timer_size / 2.0;
            let fraction =
                (remaining.as_secs_f32() / dungeon.window().as_secs_f32()).clamp(0.0, 1.0);
            let secs = remaining.as_secs_f32().ceil() as u64;
            let center = egui::pos2(cursor + radius, cy);
            Self::draw_countdown_circle(ui, center, radius, fraction, secs, dungeon.estimated);
        }
        cursor += timer_size + 12.0;

        let right_start = cursor;
        let content_right = rect.right() - 10.0;

        // Right block, row 1: reward bonuses ([icon] Label +X%).
        let mut stats_cursor = right_start;
        for (value, color, label, bonus_icon_id, embedded) in [
            (
                dungeon.loot_bonus,
                loot_color,
                "Loot",
                WHITE_BAG_OBJECT_ID,
                None,
            ),
            (
                dungeon.dust_bonus,
                dust_color,
                "Dust",
                -1,
                Some(EmbeddedIcon::DustGrey),
            ),
            (dungeon.xp_bonus, xp_color, "XP", XP_BOOSTER_OBJECT_ID, None),
        ] {
            if value <= 0 {
                continue;
            }
            let icon_size = 20.0;
            let icon_rect = egui::Rect::from_min_size(
                egui::pos2(stats_cursor, stats_y - icon_size / 2.0),
                egui::vec2(icon_size, icon_size),
            );
            let drew = if let Some(icon) = embedded {
                sprite_renderer.draw_embedded_icon(ui, icon, icon_rect)
            } else if bonus_icon_id >= 0 {
                sprite_renderer.draw_outlined_sprite_in_rect(ui, bonus_icon_id, icon_rect)
            } else {
                false
            };
            if drew {
                stats_cursor = icon_rect.right() + 3.0;
            }
            let galley = ui.painter().layout_no_wrap(
                format!("{} +{}%", label, value),
                bonus_font.clone(),
                color,
            );
            let w = galley.size().x;
            ui.painter().galley(
                egui::pos2(stats_cursor, stats_y - galley.size().y / 2.0),
                galley,
                color,
            );
            stats_cursor += w + 12.0;
        }

        // Right block, row 2: modifier chips, aligned under the reward stats.
        if has_mods {
            self.draw_mod_line(
                ui,
                dungeon,
                right_start,
                rect,
                content_right,
                expired,
                sprite_renderer,
            );
        }

        // Clipboard callout preview, right-aligned, and the live dungeon run
        // timer. While the dungeon is still joinable the timer sits just left of
        // the callout preview; once it can no longer be called (window expired or
        // non-callable) the timer takes over the far-right slot.
        let run_elapsed = dungeon.run_elapsed(now);
        let timer_text = format!("🕒 {}", format_run_timer(run_elapsed));
        // A live-ticking timer stays visible even after the join window expires;
        // only a settled (frozen) value dims to grey.
        let timer_color = if dungeon.frozen_elapsed_ms.is_some() {
            Color32::from_gray(150)
        } else {
            Color32::from_rgb(180, 205, 235)
        };
        let mut timer_right = content_right;
        if callout_active {
            if let Some(body) = &dungeon.callout {
                let callout = self.assemble_callout(
                    body,
                    dungeon.server_name.as_deref(),
                    dungeon.realm_name.as_deref(),
                    self.dungeon_join_position,
                );
                let callout_rect = if emotes::has_emote_codes(&callout) {
                    let catalog = emotes::emote_catalog();
                    emotes::draw_callout_text_right_aligned(
                        ui,
                        sprite_renderer,
                        egui::Id::new((
                            "lf_callout",
                            dungeon.timestamp.timestamp_micros(),
                            &dungeon.dungeon_name,
                        )),
                        content_right,
                        rect.center().y,
                        "📋 ",
                        &callout,
                        callout_color,
                        egui::FontId::monospace(12.0),
                        &catalog,
                        &self.owned_wardrobe_ids,
                    )
                } else {
                    ui.painter().text(
                        egui::pos2(content_right, rect.center().y),
                        egui::Align2::RIGHT_CENTER,
                        format!("📋 {}", callout),
                        egui::FontId::monospace(12.0),
                        callout_color,
                    )
                };
                timer_right = callout_rect.left() - 12.0;
            }
        }
        ui.painter().text(
            egui::pos2(timer_right, rect.center().y),
            egui::Align2::RIGHT_CENTER,
            timer_text,
            egui::FontId::monospace(12.0),
            timer_color,
        );

        // Hover tooltip: copy hint when the callout is still copyable (same as
        // boss/realm events), else a bonus summary.
        if callout_active {
            response.hover_tip("Click to copy callout");
        } else if let Some(tooltip) = Self::dungeon_bonus_tooltip(dungeon) {
            response.hover_tip(tooltip);
        }

        ui.add_space(4.0);

        // Copy the callout when the row is clicked (only while still joinable).
        if clicked {
            dungeon.callout.as_ref().map(|body| {
                self.assemble_callout(
                    body,
                    dungeon.server_name.as_deref(),
                    dungeon.realm_name.as_deref(),
                    self.dungeon_join_position,
                )
            })
        } else {
            None
        }
    }

    /// Draw the dungeon grade badge at `x`, vertically centered on `center_y`,
    /// with the grade letter drawn inside it. Returns the badge's right edge.
    /// Falls back to a colored letter badge if the grade icon asset isn't
    /// available.
    fn draw_grade_icon(
        &self,
        ui: &mut Ui,
        sprite_renderer: &mut SpriteRenderer,
        x: f32,
        center_y: f32,
        grade: Option<&str>,
        expired: bool,
    ) -> f32 {
        let size = 20.0;
        let icon_rect =
            egui::Rect::from_min_size(egui::pos2(x, center_y - size / 2.0), egui::vec2(size, size));
        let letter = grade.map(str::trim).filter(|g| !g.is_empty());
        if sprite_renderer.draw_embedded_icon(ui, Self::grade_icon(grade), icon_rect) {
            // White letter with a dark shadow keeps it readable on every gem color.
            if let Some(g) = letter {
                let font = egui::FontId::proportional(13.0);
                let fg = if expired {
                    Color32::from_gray(150)
                } else {
                    Color32::WHITE
                };
                ui.painter().text(
                    icon_rect.center() + egui::vec2(1.0, 1.0),
                    egui::Align2::CENTER_CENTER,
                    g,
                    font.clone(),
                    Color32::from_black_alpha(180),
                );
                ui.painter()
                    .text(icon_rect.center(), egui::Align2::CENTER_CENTER, g, font, fg);
            }
            return icon_rect.right();
        }
        // Fallback: colored letter badge (e.g. when assets failed to load).
        let Some(g) = letter else {
            return x;
        };
        let (bg, fg) = match g.chars().next().map(|c| c.to_ascii_uppercase()) {
            Some('S') => (Color32::from_rgb(200, 160, 40), Color32::BLACK),
            Some('A') => (Color32::from_rgb(70, 150, 220), Color32::WHITE),
            Some('B') => (Color32::from_rgb(70, 170, 150), Color32::WHITE),
            Some('C') => (Color32::from_rgb(120, 130, 140), Color32::WHITE),
            _ => (Color32::from_rgb(100, 110, 120), Color32::WHITE),
        };
        ui.painter().rect_filled(icon_rect, 4.0, bg);
        ui.painter().text(
            icon_rect.center(),
            egui::Align2::CENTER_CENTER,
            g,
            egui::FontId::proportional(12.0),
            fg,
        );
        icon_rect.right()
    }

    /// Draw the dungeon's modifier list as a single line of `[type icon] Name`
    /// chips, comma separated, color-coded by danger category.
    fn draw_mod_line(
        &self,
        ui: &mut Ui,
        dungeon: &DungeonEntry,
        text_left: f32,
        rect: egui::Rect,
        right_limit: f32,
        expired: bool,
        sprite_renderer: &mut SpriteRenderer,
    ) {
        let center_y = rect.bottom() - 13.0;
        let font = egui::FontId::proportional(12.0);
        let expired_grey = Color32::from_gray(120);
        let sep_color = if expired {
            expired_grey
        } else {
            Color32::from_rgb(120, 120, 120)
        };
        let icon_size = 20.0;
        let mut cursor = text_left;

        for (idx, chip) in dungeon.mods.iter().enumerate() {
            if cursor >= right_limit {
                break;
            }
            // Leading icon: Dimitus shows its portrait; boss/minion mods show
            // their tier-specific icon; Reward/Unique/Special show their type
            // icon; Normal shows none. Falls back to an emoji glyph if an
            // embedded type icon isn't available.
            if chip.is_dimitus {
                let icon_rect = egui::Rect::from_min_size(
                    egui::pos2(cursor, center_y - icon_size / 2.0),
                    egui::vec2(icon_size, icon_size),
                );
                if sprite_renderer.draw_outlined_sprite_in_rect(ui, DIMITUS_OBJECT_ID, icon_rect) {
                    if expired {
                        ui.painter().rect_filled(
                            icon_rect,
                            0.0,
                            Color32::from_rgba_unmultiplied(40, 40, 40, 140),
                        );
                    }
                    cursor = icon_rect.right() + 3.0;
                }
            } else if let Some(mod_icon) = chip.modifier_icon {
                let icon_rect = egui::Rect::from_min_size(
                    egui::pos2(cursor, center_y - icon_size / 2.0),
                    egui::vec2(icon_size, icon_size),
                );
                if sprite_renderer.draw_modifier_icon(ui, mod_icon, icon_rect) {
                    if expired {
                        ui.painter().rect_filled(
                            icon_rect,
                            0.0,
                            Color32::from_rgba_unmultiplied(40, 40, 40, 140),
                        );
                    }
                    cursor = icon_rect.right() + 3.0;
                }
            } else if let Some(type_icon) = Self::mod_type_icon(chip.mod_type) {
                let icon_rect = egui::Rect::from_min_size(
                    egui::pos2(cursor, center_y - icon_size / 2.0),
                    egui::vec2(icon_size, icon_size),
                );
                if sprite_renderer.draw_embedded_icon(ui, type_icon, icon_rect) {
                    if expired {
                        ui.painter().rect_filled(
                            icon_rect,
                            0.0,
                            Color32::from_rgba_unmultiplied(40, 40, 40, 140),
                        );
                    }
                    cursor = icon_rect.right() + 3.0;
                } else if let Some(glyph) = Self::mod_type_glyph(chip.mod_type) {
                    let glyph_color = if expired {
                        expired_grey
                    } else {
                        Color32::WHITE
                    };
                    let g = ui.painter().layout_no_wrap(
                        glyph.to_string(),
                        egui::FontId::proportional(12.0),
                        glyph_color,
                    );
                    let w = g.size().x;
                    ui.painter().galley(
                        egui::pos2(cursor, center_y - g.size().y / 2.0),
                        g,
                        glyph_color,
                    );
                    cursor += w + 2.0;
                }
            }

            // Modifier name in its danger color (greyed once expired).
            let color = if expired {
                expired_grey
            } else {
                Self::danger_color(chip.danger)
            };
            let galley = ui
                .painter()
                .layout_no_wrap(chip.name.clone(), font.clone(), color);
            let w = galley.size().x;
            ui.painter().galley(
                egui::pos2(cursor, center_y - galley.size().y / 2.0),
                galley,
                color,
            );
            cursor += w;

            // Comma separator between chips.
            if idx + 1 < dungeon.mods.len() {
                let sep = ui
                    .painter()
                    .layout_no_wrap(", ".to_string(), font.clone(), sep_color);
                let sw = sep.size().x;
                ui.painter().galley(
                    egui::pos2(cursor, center_y - sep.size().y / 2.0),
                    sep,
                    sep_color,
                );
                cursor += sw;
            }
        }
    }

    /// Draw the join countdown as a depleting pie with the remaining whole
    /// seconds in the center. `fraction` is remaining/total in `0.0..=1.0`; the
    /// fill shrinks clockwise from the top and shifts green -> red as it runs
    /// down.
    fn draw_countdown_circle(
        ui: &mut Ui,
        center: egui::Pos2,
        radius: f32,
        fraction: f32,
        secs: u64,
        estimated: bool,
    ) {
        use std::f32::consts::{FRAC_PI_2, TAU};

        let painter = ui.painter();
        let fraction = fraction.clamp(0.0, 1.0);

        // Track behind the fill.
        painter.circle_filled(
            center,
            radius,
            Color32::from_rgba_unmultiplied(255, 255, 255, 25),
        );

        // Pie wedge for the remaining time, as a triangle fan from the center.
        // Darker green -> yellow -> red as time runs out, so the white number
        // stays readable.
        let fill_color = Color32::from_rgb(
            egui::lerp(40.0..=170.0, 1.0 - fraction) as u8,
            egui::lerp(140.0..=45.0, 1.0 - fraction) as u8,
            45,
        );
        // The empty wedge grows clockwise from 12 o'clock as time elapses, so the
        // remaining wedge starts past the empty part and sweeps clockwise back to
        // the top (egui y-down: increasing angle is clockwise).
        let segments = 48usize;
        let steps = ((segments as f32) * fraction).ceil() as usize;
        if steps > 0 {
            let span = fraction * TAU;
            let start = -FRAC_PI_2 + (1.0 - fraction) * TAU;
            let mut mesh = egui::epaint::Mesh::default();
            let uv = egui::epaint::WHITE_UV;
            mesh.vertices.push(egui::epaint::Vertex {
                pos: center,
                uv,
                color: fill_color,
            });
            for i in 0..=steps {
                let angle = start + (i as f32 / steps as f32) * span;
                let p = center + radius * egui::vec2(angle.cos(), angle.sin());
                mesh.vertices.push(egui::epaint::Vertex {
                    pos: p,
                    uv,
                    color: fill_color,
                });
            }
            for i in 1..=(steps as u32) {
                mesh.indices.extend_from_slice(&[0, i, i + 1]);
            }
            painter.add(egui::Shape::mesh(mesh));
        }

        // Remaining seconds in the center. Estimated (party-call) windows append
        // a `?` to flag that the time isn't exact.
        let label = if estimated {
            format!("{}?", secs)
        } else {
            secs.to_string()
        };
        painter.text(
            center,
            egui::Align2::CENTER_CENTER,
            label,
            egui::FontId::proportional(11.0),
            Color32::WHITE,
        );
    }

    /// Build a hover tooltip describing a dungeon's reward bonuses, in the order
    /// loot, dust, XP. Returns `None` when all bonuses are zero.
    fn dungeon_bonus_tooltip(dungeon: &DungeonEntry) -> Option<String> {
        let mut lines = Vec::new();
        if dungeon.loot_bonus > 0 {
            lines.push(format!("Loot bonus: +{}%", dungeon.loot_bonus));
        }
        if dungeon.dust_bonus > 0 {
            lines.push(format!("Dust bonus: +{}%", dungeon.dust_bonus));
        }
        if dungeon.xp_bonus > 0 {
            lines.push(format!("XP bonus: +{}%", dungeon.xp_bonus));
        }
        if lines.is_empty() {
            None
        } else {
            Some(lines.join("\n"))
        }
    }
}

impl Panel for LiveFeedPanel {
    fn show(&mut self, ui: &mut egui::Ui, ctx: &mut PanelContext) -> Vec<AppAction> {
        // A captured connection means the *verified* main loaded a map this
        // session. A mule tentatively accepted before the main (Connected but
        // not yet verified) must not clear the hint -- only the main's own map
        // change should.
        if ctx.account_verified {
            self.has_captured_connection = true;
        }
        // Show the mid-game capture hint only until the first connection is
        // captured; ignore the transient disconnects that portals cause.
        self.awaiting_first_map = !self.has_captured_connection;
        let labels = ctx.labels;
        let account_data = ctx.account_data;
        self.owned_wardrobe_ids = std::sync::Arc::clone(&account_data.owned_wardrobe_ids);
        let get_label = |char_id: i32| -> Option<String> { labels.get(&char_id).cloned() };
        let get_appearance = |char_id: i32| -> Option<(i32, u32, u32)> {
            crate::panels::character_appearance(account_data, char_id)
        };
        self.render(
            ui,
            ctx.sprite_renderer,
            get_label,
            get_appearance,
            ctx.shadcn,
        );
        let mut actions: Vec<AppAction> = Vec::new();
        if self.pending_header_settings_save {
            self.pending_header_settings_save = false;
            actions.push(AppAction::SaveLiveFeedHeaderSettings {
                call_for_party: self.call_for_party,
                include_server_name: self.include_server_name,
                include_realm_name: self.include_realm_name,
            });
        }
        if self.pending_filter_settings_save {
            self.pending_filter_settings_save = false;
            actions.push(AppAction::SaveLiveFeedFilterSettings(
                self.current_filter_settings(),
            ));
        }
        if self.pending_clip_buttons_save {
            self.pending_clip_buttons_save = false;
            actions.push(AppAction::SaveQuickClipButtons(
                self.custom_clip_buttons.clone(),
            ));
        }
        actions.append(&mut self.pending_actions);
        actions
    }
}

/// Render the Live Feed Taskbar: a full-width, wrapping row of progress pills
/// for the tracked missions and Daily Quest Chests, followed by a separator.
pub(crate) fn render_taskbar_row(
    ui: &mut Ui,
    sr: &mut SpriteRenderer,
    shadcn: &Shadcn,
    items: &[crate::panels::taskbar::TaskbarItem],
    quests_stale: bool,
) {
    // Eligible items first (bright), dimmed items (ineligible tasks and chains
    // still waiting on a cooldown partner) pushed to the right regardless of
    // their progress. Within each group, more-progressed items come first; on
    // equal progress, missions sit ahead of (left of) standalone mark quests.
    // Stable, so remaining ties keep their build order.
    let mut order: Vec<usize> = (0..items.len()).collect();
    order.sort_by(|&a, &b| {
        items[a]
            .dim_right()
            .cmp(&items[b].dim_right())
            .then_with(|| {
                items[b]
                    .fraction()
                    .partial_cmp(&items[a].fraction())
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
            .then_with(|| items[a].is_mark_quest().cmp(&items[b].is_mark_quest()))
    });

    // The Taskbar shares the darker Widget-Bar band; a full-width separator sets
    // it off from the Widget Bar above (mirroring how the Widget Bar is bracketed
    // from the tabs). The band's bottom inner margin and closing divider provide
    // the space below, so no trailing separator is drawn here.
    shadcn.full_width_separator(ui);

    ui.horizontal_wrapped(|ui| {
        ui.set_min_height(26.0);
        ui.spacing_mut().item_spacing = egui::vec2(6.0, 6.0);

        // Leading compass icon marks the row as the Live Feed Taskbar. Stamp a
        // 1px black silhouette in the four cardinal offsets first so the icon
        // gets the same crisp outline the pill sprites carry.
        let (crect, cresp) = ui.allocate_exact_size(egui::vec2(22.0, 22.0), egui::Sense::hover());
        let icon_rect = crect.shrink(1.0);
        for off in [
            egui::vec2(-1.0, 0.0),
            egui::vec2(1.0, 0.0),
            egui::vec2(0.0, -1.0),
            egui::vec2(0.0, 1.0),
        ] {
            sr.draw_embedded_icon_tinted(
                ui,
                EmbeddedIcon::Compass,
                icon_rect.translate(off),
                Color32::BLACK,
            );
        }
        sr.draw_embedded_icon(ui, EmbeddedIcon::Compass, icon_rect);
        cresp.hover_tip("Taskbar - tracked mission and quest progress");

        for &i in &order {
            render_taskbar_item(ui, sr, shadcn, &items[i], quests_stale);
        }
    });
}

/// One drawn segment of a Taskbar chip: an optional text prefix (the grave
/// difficulty range), an icon, and a trailing count string.
struct ChipSeg {
    prefix: Option<String>,
    icon: crate::panels::missions::ObjIcon,
    text: String,
}

/// Draw one white-outlined chip (matching the Widget Bar) from grouped
/// segments. Segments within a group use plain spacing; groups are separated by
/// a `|` when `choice` (mutually-exclusive varieties). Returns the hover
/// response so the caller can attach a tooltip.
fn paint_chip(
    ui: &mut Ui,
    sr: &mut SpriteRenderer,
    shadcn: &Shadcn,
    groups: &[Vec<ChipSeg>],
    choice: bool,
    dimmed: bool,
    stale: bool,
) -> egui::Response {
    use crate::panels::missions::{paint_obj_icon, ObjIcon};
    // Stale (expired, un-refetched) quest pills read as dimmed too, but carry a
    // red outline instead of the normal border.
    let faded = dimmed || stale;
    let text_col = if faded {
        Color32::from_gray(150)
    } else {
        Color32::from_gray(225)
    };
    let font = egui::FontId::proportional(12.5);
    let layout = |ui: &Ui, s: &str, col: Color32| {
        ui.painter()
            .layout_no_wrap(s.to_string(), font.clone(), col)
    };

    let icon_sz = 20.0;
    let pad = 6.0;
    let gap = 4.0;
    let prefix_gap = 1.0;
    let seg_gap = 8.0;

    struct Prepared {
        prefix: Option<std::sync::Arc<egui::Galley>>,
        icon: ObjIcon,
        text: std::sync::Arc<egui::Galley>,
    }
    let prepared: Vec<Vec<Prepared>> = groups
        .iter()
        .map(|g| {
            g.iter()
                .map(|s| Prepared {
                    prefix: s
                        .prefix
                        .as_ref()
                        .filter(|p| !p.is_empty())
                        .map(|p| layout(ui, p, text_col)),
                    icon: s.icon.clone(),
                    text: layout(ui, &s.text, text_col),
                })
                .collect()
        })
        .collect();

    // Choice varieties separate with a `|`; everything else uses plain spacing.
    let sep_gal = choice.then(|| layout(ui, "|", Color32::from_gray(140)));

    let seg_w = |p: &Prepared| {
        let pre = p.prefix.as_ref().map_or(0.0, |g| g.size().x + prefix_gap);
        pre + icon_sz + gap + p.text.size().x
    };
    let mut content_w = 0.0_f32;
    for (gi, g) in prepared.iter().enumerate() {
        if gi > 0 {
            content_w += match &sep_gal {
                Some(sg) => seg_gap + sg.size().x + seg_gap,
                None => seg_gap,
            };
        }
        for (si, p) in g.iter().enumerate() {
            if si > 0 {
                content_w += seg_gap;
            }
            content_w += seg_w(p);
        }
    }

    let h = 26.0;
    let (rect, resp) =
        ui.allocate_exact_size(egui::vec2(content_w + pad * 2.0, h), egui::Sense::hover());

    let bg = shadcn.colors().secondary;
    let border = shadcn.colors().border;
    let (bg, border) = if stale {
        (
            Color32::from_rgba_unmultiplied(bg.r(), bg.g(), bg.b(), 150),
            Color32::from_rgb(210, 55, 55),
        )
    } else if dimmed {
        (
            Color32::from_rgba_unmultiplied(bg.r(), bg.g(), bg.b(), 150),
            Color32::from_rgba_unmultiplied(border.r(), border.g(), border.b(), 120),
        )
    } else {
        (bg, border)
    };
    ui.painter().rect_filled(rect, 4.0, bg);
    ui.painter().rect_stroke(
        rect,
        4.0,
        egui::Stroke::new(1.0_f32, border),
        egui::StrokeKind::Inside,
    );

    let tint = if faded {
        Color32::from_gray(150)
    } else {
        Color32::WHITE
    };
    let mut x = rect.left() + pad;
    for (gi, g) in prepared.iter().enumerate() {
        if gi > 0 {
            if let Some(sg) = &sep_gal {
                let sx = x + seg_gap;
                ui.painter().galley(
                    egui::pos2(sx, rect.center().y - sg.size().y * 0.5),
                    sg.clone(),
                    Color32::from_gray(140),
                );
                x = sx + sg.size().x + seg_gap;
            } else {
                x += seg_gap;
            }
        }
        for (si, p) in g.iter().enumerate() {
            if si > 0 {
                x += seg_gap;
            }
            if let Some(pg) = &p.prefix {
                ui.painter().galley(
                    egui::pos2(x, rect.center().y - pg.size().y * 0.5),
                    pg.clone(),
                    text_col,
                );
                x += pg.size().x + prefix_gap;
            }
            let icon_rect = egui::Rect::from_min_size(
                egui::pos2(x, rect.center().y - icon_sz * 0.5),
                egui::vec2(icon_sz, icon_sz),
            );
            paint_obj_icon(ui, sr, &p.icon, icon_rect, tint);
            let text_x = icon_rect.right() + gap;
            ui.painter().galley(
                egui::pos2(text_x, rect.center().y - p.text.size().y * 0.5),
                p.text.clone(),
                text_col,
            );
            x = text_x + p.text.size().x;
        }
    }
    resp
}

/// Chip segment-groups for a mission pill. A choice (OR) mission yields one
/// group per variety (rendered `|`-separated); everything else is one group.
fn mission_chip_groups(m: &crate::panels::taskbar::MissionTask) -> (Vec<Vec<ChipSeg>>, bool) {
    let segs: Vec<ChipSeg> = m
        .objs
        .iter()
        .map(|o| ChipSeg {
            prefix: (!o.prefix.is_empty()).then(|| o.prefix.clone()),
            icon: o.icon.clone(),
            text: if o.qualifier.is_empty() {
                format!("x {}", o.remaining)
            } else {
                format!("{} x {}", o.qualifier, o.remaining)
            },
        })
        .collect();
    if m.choice {
        (segs.into_iter().map(|s| vec![s]).collect(), true)
    } else {
        (vec![segs], false)
    }
}

/// Chip segment-groups for a standalone mark-quest pill: one `[mark] x N` group
/// per still-needed mark type.
fn quest_chip_groups(q: &crate::panels::taskbar::QuestTask) -> Vec<Vec<ChipSeg>> {
    use crate::panels::missions::ObjIcon;
    let segs: Vec<ChipSeg> = q
        .marks
        .iter()
        .map(|mk| ChipSeg {
            prefix: None,
            icon: ObjIcon::Object(mk.mark_id),
            text: format!("x {}", mk.remaining),
        })
        .collect();
    vec![segs]
}

/// Chip segment-groups for a combined mission+quest pill. Per dungeon variety
/// the pill shows the mark pickups first, then any remaining portal-only runs:
/// a run drops one mark for every quest the variety covers, so the marks need
/// `max(remaining)` runs and only the surplus is portal-only. When the marks
/// already cover every run (`max(remaining) >= dungeon_runs`) just the marks
/// show; with no marks left just the portals show. A choice/tie yields one
/// `|`-separated group per variety.
fn combined_chip_groups(variants: &[crate::panels::taskbar::CombinedVariant]) -> Vec<Vec<ChipSeg>> {
    use crate::panels::missions::ObjIcon;
    variants
        .iter()
        .filter_map(|v| {
            let mut segs: Vec<ChipSeg> = Vec::new();
            let marks: Vec<_> = v
                .marks
                .iter()
                .filter(|m| m.mark_id > 0 && m.remaining > 0)
                .collect();
            if !marks.is_empty() {
                for m in &marks {
                    segs.push(ChipSeg {
                        prefix: None,
                        icon: ObjIcon::Object(m.mark_id),
                        text: format!("x {}", m.remaining),
                    });
                }
                let runs_for_marks = marks.iter().map(|m| m.remaining).max().unwrap_or(0);
                let extra_portals = v.dungeon_runs - runs_for_marks;
                if extra_portals > 0 {
                    segs.push(ChipSeg {
                        prefix: None,
                        icon: v.portal_icon.clone(),
                        text: format!("x {extra_portals}"),
                    });
                }
            } else if v.dungeon_runs > 0 {
                segs.push(ChipSeg {
                    prefix: None,
                    icon: v.portal_icon.clone(),
                    text: format!("x {}", v.dungeon_runs),
                });
            }
            (!segs.is_empty()).then_some(segs)
        })
        .collect()
}

/// Render one processed Taskbar item: a plain pill, a fused mission+quest pill,
/// or a chain of linked missions.
fn render_taskbar_item(
    ui: &mut Ui,
    sr: &mut SpriteRenderer,
    shadcn: &Shadcn,
    item: &crate::panels::taskbar::TaskbarItem,
    quests_stale: bool,
) {
    use crate::panels::taskbar::TaskbarItem;
    match item {
        TaskbarItem::Single(t) => render_single_pill(ui, sr, shadcn, t, quests_stale),
        TaskbarItem::Combined(c) => render_combined_pill(ui, sr, shadcn, c, quests_stale),
        TaskbarItem::Chain(g) => render_chain(ui, sr, shadcn, g, quests_stale),
    }
}

/// Render a plain mission or quest pill. Hovering shows the full card.
fn render_single_pill(
    ui: &mut Ui,
    sr: &mut SpriteRenderer,
    shadcn: &Shadcn,
    task: &crate::panels::taskbar::TaskbarTask,
    quests_stale: bool,
) {
    use crate::panels::taskbar::TaskbarTask;
    let dimmed = !task.eligible();
    let stale = quests_stale && matches!(task, TaskbarTask::Quest(_));
    let (groups, choice) = match task {
        TaskbarTask::Mission(m) => mission_chip_groups(m),
        TaskbarTask::Quest(q) => (quest_chip_groups(q), false),
    };
    if groups.iter().all(|g| g.is_empty()) {
        return;
    }
    let resp = paint_chip(ui, sr, shadcn, &groups, choice, dimmed, stale);
    if stale {
        resp.hover_tip_ui(|ui| {
            ui.label(
                RichText::new(crate::panels::quest::STALE_QUEST_TOOLTIP)
                    .italics()
                    .color(Color32::from_rgb(210, 55, 55)),
            );
        });
        return;
    }
    resp.hover_tip_ui(|ui| match task {
        TaskbarTask::Mission(m) => {
            crate::panels::missions::render_mission_tooltip(
                ui,
                sr,
                &m.entry,
                m.current_char,
                &m.tooltip_objs,
                m.choice,
            );
        }
        TaskbarTask::Quest(q) => {
            crate::panels::quest::render_quest_tooltip(
                ui,
                sr,
                &q.quest,
                &q.item_counts,
                q.seasonal,
                q.mark_mode,
                &std::collections::HashSet::new(),
            );
        }
    });
}

/// Render a fused mission+quest pill. The hover shows the Mission and the
/// Quest(s) side by side in two columns, separated by a vertical divider.
fn render_combined_pill(
    ui: &mut Ui,
    sr: &mut SpriteRenderer,
    shadcn: &Shadcn,
    c: &crate::panels::taskbar::CombinedTask,
    quests_stale: bool,
) {
    let dimmed = !c.eligible;
    let groups = combined_chip_groups(&c.variants);
    if groups.is_empty() {
        return;
    }
    let resp = paint_chip(ui, sr, shadcn, &groups, c.choice, dimmed, quests_stale);
    // Only reproduce the objectives matching the pill's locked variant(s). A
    // choice (OR) mission that locked onto one dungeon must not list the drop
    // locations of the alternatives it didn't pick.
    let variant_dungeons: std::collections::HashSet<String> = c
        .variants
        .iter()
        .map(|v| crate::panels::taskbar::canonical_match_dungeon(&v.dungeon_name))
        .collect();
    let mut tooltip_objs: Vec<usize> = c
        .entry
        .objectives
        .iter()
        .enumerate()
        .filter(|(_, o)| {
            o.dungeon_name
                .as_deref()
                .map(crate::panels::taskbar::canonical_match_dungeon)
                .is_some_and(|d| variant_dungeons.contains(&d))
        })
        .map(|(i, _)| i)
        .collect();
    // Fallback (e.g. a grave-difficulty reframe whose objective has no dungeon
    // name to match): reproduce every objective as before.
    if tooltip_objs.is_empty() {
        tooltip_objs = (0..c.entry.objectives.len()).collect();
    }
    // The mission column already shows the drop locations for the dungeons it
    // renders; suppress those same dungeons in the quest column so an Advanced
    // Kogbold mark doesn't render a second (base-dungeon) "Drops from" section.
    let mission_dungeons: std::collections::HashSet<String> = tooltip_objs
        .iter()
        .filter_map(|&i| c.entry.objectives[i].dungeon_name.as_deref())
        .map(crate::panels::taskbar::canonical_match_dungeon)
        .collect();
    resp.hover_tip_ui(|ui| {
        // A grave-difficulty reframe clarifies which dungeon it now stands in for.
        if c.partial {
            if let Some(v) = c.variants.first() {
                ui.label(
                    egui::RichText::new(format!("Run {} to advance this mission", v.dungeon_name))
                        .italics()
                        .weak(),
                );
            }
        }
        ui.horizontal_top(|ui| {
            let divider = ui.visuals().widgets.noninteractive.bg_stroke;
            let mission_rect = ui
                .vertical(|ui| {
                    ui.set_max_width(300.0);
                    ui.label(
                        egui::RichText::new("Mission")
                            .size(11.0)
                            .strong()
                            .color(Color32::from_gray(150)),
                    );
                    crate::panels::missions::render_mission_tooltip(
                        ui,
                        sr,
                        &c.entry,
                        c.current_char,
                        &tooltip_objs,
                        c.choice,
                    );
                })
                .response
                .rect;

            ui.add_space(13.0);

            let quest_rect = ui
                .vertical(|ui| {
                    ui.set_max_width(300.0);
                    ui.label(
                        egui::RichText::new("Quest")
                            .size(11.0)
                            .strong()
                            .color(Color32::from_gray(150)),
                    );
                    for (i, q) in c.quests.iter().enumerate() {
                        if i > 0 {
                            ui.separator();
                        }
                        if quests_stale {
                            ui.label(
                                RichText::new(crate::panels::quest::STALE_QUEST_TOOLTIP)
                                    .italics()
                                    .color(Color32::from_rgb(210, 55, 55)),
                            );
                            continue;
                        }
                        crate::panels::quest::render_quest_tooltip(
                            ui,
                            sr,
                            q,
                            &c.item_counts,
                            c.seasonal,
                            c.mark_mode,
                            &mission_dungeons,
                        );
                    }
                })
                .response
                .rect;

            // Vertical divider spanning only the taller of the two columns.
            let x = (mission_rect.right() + quest_rect.left()) * 0.5;
            let top = mission_rect.top().min(quest_rect.top());
            let bottom = mission_rect.bottom().max(quest_rect.bottom());
            ui.painter().vline(x, top..=bottom, divider);
        });
    });
}

/// Render a chain of linked missions as adjacent pills joined by a chain-link
/// glyph. A chain waiting on a cooldown partner is drawn dimmed. Pills are
/// allocated directly into the parent Taskbar row (not a nested layout) so they
/// share the same vertical centering as every other pill.
fn render_chain(
    ui: &mut Ui,
    sr: &mut SpriteRenderer,
    shadcn: &Shadcn,
    g: &crate::panels::taskbar::ChainGroup,
    quests_stale: bool,
) {
    use crate::panels::taskbar::TaskbarTask;
    let group_dim = g.dimmed();
    let prev_gap = ui.spacing().item_spacing.x;
    ui.spacing_mut().item_spacing.x = 4.0;
    let mut drawn = false;
    for member in g.members.iter() {
        let (groups, choice) = match &member.task {
            TaskbarTask::Mission(m) => mission_chip_groups(m),
            TaskbarTask::Quest(q) => (quest_chip_groups(q), false),
        };
        if groups.iter().all(|gr| gr.is_empty()) {
            continue;
        }
        // Only link members that actually render, so an empty member can't leave
        // an orphaned chain glyph.
        if drawn {
            draw_chain_link(ui, group_dim);
        }
        drawn = true;
        let stale = quests_stale && matches!(&member.task, TaskbarTask::Quest(_));
        let dimmed =
            member.dimmed || matches!(&member.task, TaskbarTask::Mission(m) if !m.eligible);
        let resp = paint_chip(ui, sr, shadcn, &groups, choice, dimmed, stale);
        if stale {
            resp.hover_tip_ui(|ui| {
                ui.label(
                    RichText::new(crate::panels::quest::STALE_QUEST_TOOLTIP)
                        .italics()
                        .color(Color32::from_rgb(210, 55, 55)),
                );
            });
            continue;
        }
        match &member.task {
            TaskbarTask::Mission(m) => {
                resp.hover_tip_ui(|ui| {
                    crate::panels::missions::render_mission_tooltip(
                        ui,
                        sr,
                        &m.entry,
                        m.current_char,
                        &m.tooltip_objs,
                        m.choice,
                    );
                });
            }
            TaskbarTask::Quest(q) => {
                resp.hover_tip_ui(|ui| {
                    crate::panels::quest::render_quest_tooltip(
                        ui,
                        sr,
                        &q.quest,
                        &q.item_counts,
                        q.seasonal,
                        q.mark_mode,
                        &std::collections::HashSet::new(),
                    );
                });
            }
        }
    }
    ui.spacing_mut().item_spacing.x = prev_gap;
}

/// Draw the chain-link glyph (two interlocking rings) between chained pills.
fn draw_chain_link(ui: &mut Ui, dim: bool) {
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(16.0, 26.0), egui::Sense::hover());
    let col = if dim {
        Color32::from_gray(120)
    } else {
        Color32::from_gray(200)
    };
    let c = rect.center();
    for dx in [-3.0_f32, 3.0] {
        let r = egui::Rect::from_center_size(egui::pos2(c.x + dx, c.y), egui::vec2(9.0, 6.0));
        ui.painter().rect_stroke(
            r,
            3.0,
            egui::Stroke::new(1.5_f32, col),
            egui::StrokeKind::Inside,
        );
    }
    resp.hover_tip("Run these together - progressing one advances the other");
}

#[cfg(test)]
mod tests {
    use super::*;
    use realmhound_core::settings::NexusMarker;
    use realmhound_core::thanks::AreaUnlockKind;

    fn combined_variant(
        mark_id: i32,
        mark_count: i32,
        dungeon_runs: i32,
    ) -> crate::panels::taskbar::CombinedVariant {
        combined_variant_marks(&[(mark_id, mark_count)], dungeon_runs)
    }

    #[test]
    fn exaltation_entry_formats_progress_and_exalted_and_respects_filter() {
        use realmhound_core::api::ExaltationStat;
        use realmhound_core::loot::class_ids;

        let in_progress =
            ExaltationEntry::new(class_ids::PALADIN, ExaltationStat::Wisdom, 38, 1, false);
        assert_eq!(
            in_progress.format_summary(),
            "Paladin: WIS progress 3/5 8/20 (+1)"
        );
        assert_eq!(
            in_progress.icon_item_id(),
            ExaltationStat::Wisdom.banner_item_id()
        );

        let milestone =
            ExaltationEntry::new(class_ids::PALADIN, ExaltationStat::Wisdom, 50, 1, true);
        assert_eq!(
            milestone.format_summary(),
            "Paladin: WIS increased! 4/5 0/25 (+1)"
        );
        assert_eq!(
            milestone.icon_item_id(),
            ExaltationStat::Wisdom.potion_item_id()
        );

        let maxed = ExaltationEntry::new(class_ids::PALADIN, ExaltationStat::Wisdom, 75, 1, true);
        assert_eq!(
            maxed.format_summary(),
            "Paladin: WIS increased! 5/5 EXALTED (+1)"
        );
        assert_eq!(
            maxed.icon_item_id(),
            ExaltationStat::Wisdom.potion_item_id()
        );

        let mut panel = LiveFeedPanel::new();
        let entry = FeedEntry::Exaltation(in_progress);
        assert!(panel.entry_passes_filter(&entry));
        panel.show_exaltations = false;
        assert!(!panel.entry_passes_filter(&entry));
    }

    fn combined_variant_marks(
        marks: &[(i32, i32)],
        dungeon_runs: i32,
    ) -> crate::panels::taskbar::CombinedVariant {
        crate::panels::taskbar::CombinedVariant {
            dungeon_name: "Ocean Trench".to_string(),
            portal_icon: crate::panels::missions::ObjIcon::None,
            marks: marks
                .iter()
                .map(
                    |&(mark_id, remaining)| crate::panels::taskbar::VariantMark {
                        mark_id,
                        remaining,
                    },
                )
                .collect(),
            dungeon_runs,
        }
    }

    #[test]
    fn combined_split_lists_every_mark_the_dungeon_drops() {
        // Two quests need a mark from the same dungeon: both marks show, and
        // because the same runs drop both, only the larger requirement eats
        // runs (4 runs, 3 marks needed -> one portal-only run left).
        let groups = combined_chip_groups(&[combined_variant_marks(&[(50, 2), (60, 3)], 4)]);
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].len(), 3);
        assert_eq!(groups[0][0].text, "x 2");
        assert_eq!(groups[0][1].text, "x 3");
        assert_eq!(groups[0][2].text, "x 1");
    }

    #[test]
    fn combined_split_shows_marks_then_leftover_portals() {
        // 4 dungeon runs, 2 marks left: collect 2 marks (which also clear 2
        // runs), then 2 portal-only runs.
        let groups = combined_chip_groups(&[combined_variant(50, 2, 4)]);
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].len(), 2);
        assert_eq!(groups[0][0].text, "x 2");
        assert_eq!(groups[0][1].text, "x 2");
    }

    #[test]
    fn combined_split_marks_only_when_marks_cover_runs() {
        // Marks >= runs: every run drops a mark, so only the marks show.
        let groups = combined_chip_groups(&[combined_variant(50, 4, 4)]);
        assert_eq!(groups[0].len(), 1);
        assert_eq!(groups[0][0].text, "x 4");

        let groups = combined_chip_groups(&[combined_variant(50, 5, 4)]);
        assert_eq!(groups[0].len(), 1);
        assert_eq!(groups[0][0].text, "x 5");
    }

    #[test]
    fn combined_split_portals_only_when_no_marks() {
        // No marks left (or a portal-only variant): just the dungeon runs.
        let groups = combined_chip_groups(&[combined_variant(50, 0, 4)]);
        assert_eq!(groups[0].len(), 1);
        assert_eq!(groups[0][0].text, "x 4");

        let groups = combined_chip_groups(&[combined_variant(0, 0, 3)]);
        assert_eq!(groups[0].len(), 1);
        assert_eq!(groups[0][0].text, "x 3");
    }

    /// Owned default callout inputs for tests. Returned as a tuple so the
    /// borrowed [`DungeonCalloutParams`] can reference stable locals.
    fn test_callout_inputs() -> (
        Vec<realmhound_core::settings::RewardModEntry>,
        std::collections::BTreeMap<String, String>,
    ) {
        (
            realmhound_core::settings::default_reward_mods(),
            std::collections::BTreeMap::new(),
        )
    }

    /// Build default [`DungeonCalloutParams`] borrowing the provided owned inputs.
    fn test_params<'a>(
        mods: &'a [realmhound_core::settings::RewardModEntry],
        overrides: &'a std::collections::BTreeMap<String, String>,
    ) -> crate::panels::dungeon_callout::DungeonCalloutParams<'a> {
        crate::panels::dungeon_callout::DungeonCalloutParams {
            name_style: realmhound_core::settings::DungeonNameStyle::Short,
            name_overrides: overrides,
            loot_label: realmhound_core::settings::LootLabel::Lb,
            dust_label: realmhound_core::settings::DustLabel::Db,
            xp_label: realmhound_core::settings::XpLabel::None,
            loot_threshold: 5,
            dust_threshold: 10,
            xp_threshold: 10,
            call_event_mods: true,
            percent: false,
            reward_mods: mods,
            learned_event_mods: &[],
            origin_status: None,
        }
    }

    fn boss_call_count(panel: &LiveFeedPanel) -> usize {
        panel
            .entries
            .iter()
            .filter(|e| matches!(e, FeedEntry::BossCall(_)))
            .count()
    }

    fn sample_dungeon_entry() -> FeedEntry {
        let (mods, ov) = test_callout_inputs();
        let params = test_params(&mods, &ov);
        FeedEntry::Dungeon(DungeonEntry::new(
            "Snake Pit".to_string(),
            Some(1234),
            &[],
            None,
            &params,
            None,
            None,
            None,
            std::time::Instant::now(),
            false,
        ))
    }

    #[test]
    fn notification_and_warning_toggles_gate_entry_visibility() {
        let mut panel = LiveFeedPanel::new();

        let dungeon = sample_dungeon_entry();
        let boss =
            FeedEntry::BossCall(BossCallEntry::new(2471, "Cube God".to_string(), None, None));
        let warning = FeedEntry::Warning(WarningEntry::new(
            "Realm closed!".to_string(),
            WarningSeverity::Red,
            false,
        ));
        let dust = FeedEntry::DustFull(DustFullEntry::new(false, DustType::Red));

        // Defaults: everything passes.
        assert!(panel.entry_passes_filter(&dungeon));
        assert!(panel.entry_passes_filter(&boss));
        assert!(panel.entry_passes_filter(&warning));
        assert!(panel.entry_passes_filter(&dust));

        panel.show_dungeon_entries = false;
        panel.show_boss_calls = false;
        panel.show_realm_warnings = false;
        panel.show_dust_full = false;

        assert!(!panel.entry_passes_filter(&dungeon));
        assert!(!panel.entry_passes_filter(&boss));
        assert!(!panel.entry_passes_filter(&warning));
        assert!(!panel.entry_passes_filter(&dust));
    }

    #[test]
    fn loot_drops_toggle_hides_loot_entries() {
        let mut panel = LiveFeedPanel::new();
        let boss =
            FeedEntry::BossCall(BossCallEntry::new(2471, "Cube God".to_string(), None, None));

        // Turning off loot drops must not affect non-loot entries.
        panel.show_loot_drops = false;
        assert!(panel.entry_passes_filter(&boss));
    }

    #[test]
    fn push_key_pop_adds_entry_without_expiry() {
        let mut panel = LiveFeedPanel::new();
        panel.push_key_pop(1234, "Snake Pit".to_string(), "Alice".to_string(), true);
        let entry = panel
            .entries
            .iter()
            .find_map(|e| match e {
                FeedEntry::KeyPop(k) => Some(k),
                _ => None,
            })
            .expect("key pop entry present");
        assert_eq!(entry.opener, "Alice");
        assert_eq!(entry.dungeon_name, "Snake Pit");
        assert_eq!(entry.key_id, 1234);
        assert_eq!(
            entry.callout(&panel.key_pop_thanks),
            Some("Thanks Alice for the key!".to_string())
        );
    }

    fn newest_area_unlock(panel: &LiveFeedPanel) -> &AreaUnlockEntry {
        panel
            .entries
            .iter()
            .find_map(|entry| match entry {
                FeedEntry::AreaUnlock(unlock) => Some(unlock),
                _ => None,
            })
            .expect("area unlock entry present")
    }

    #[test]
    fn key_pop_uses_the_custom_thanks_template() {
        let mut panel = LiveFeedPanel::new();
        panel.key_pop_thanks = "Ty [Name]!".to_string();
        panel.push_key_pop(1234, "Snake Pit".to_string(), "Alice".to_string(), true);
        let entry = panel
            .entries
            .iter()
            .find_map(|e| match e {
                FeedEntry::KeyPop(k) => Some(k),
                _ => None,
            })
            .expect("key pop entry present");
        assert_eq!(
            entry.callout(&panel.key_pop_thanks),
            Some("Ty Alice!".to_string())
        );
    }

    #[test]
    fn area_unlock_uses_the_custom_thanks_templates() {
        let mut panel = LiveFeedPanel::new();
        panel.area_unlock_inc_thanks = "Cheers [Name]!".to_string();
        panel.push_area_unlock(
            "Wine Cellar unlocked".to_string(),
            AreaUnlockKind::Inc,
            vec![(1, "Alice".to_string())],
            vec![(String::new(), "Alice".to_string())],
        );
        assert_eq!(
            newest_area_unlock(&panel).callout(&panel.area_unlock_thanks()),
            Some("Cheers Alice!".to_string())
        );
    }

    #[test]
    fn area_unlock_defaults_keep_the_shipped_messages() {
        let mut panel = LiveFeedPanel::new();
        panel.push_area_unlock(
            "Sanctuary runes".to_string(),
            AreaUnlockKind::Runes,
            vec![(1, "Greenmun".to_string())],
            vec![("sword".to_string(), "Greenmun".to_string())],
        );
        assert_eq!(
            newest_area_unlock(&panel).callout(&panel.area_unlock_thanks()),
            Some("Thanks Greenmun for the sword rune!".to_string())
        );
    }

    #[test]
    fn area_unlock_without_non_local_poppers_has_no_thanks() {
        let mut panel = LiveFeedPanel::new();
        panel.push_area_unlock(
            "The Void unlocked".to_string(),
            AreaUnlockKind::Vial,
            vec![(1, "Lovens".to_string())],
            Vec::new(),
        );
        let unlock = newest_area_unlock(&panel);
        assert!(!unlock.has_thanks());
        assert_eq!(unlock.callout(&panel.area_unlock_thanks()), None);
    }

    #[test]
    fn recovered_area_unlock_uses_current_templates_without_replaying() {
        use crate::processing::contract::{LiveEventEntry, LiveEventView, LiveEventWindow};

        let mut panel = LiveFeedPanel::new();
        panel.area_unlock_inc_thanks = "Cheers [Name]!".to_string();
        let window = LiveEventWindow {
            events: vec![LiveEventEntry {
                seq: 1,
                at: chrono::Utc::now(),
                event: LiveEventView::AreaUnlock {
                    title: "Wine Cellar unlocked".to_string(),
                    kind: AreaUnlockKind::Inc,
                    contributions: vec![(1, "Alice".to_string())],
                    thanks: vec![(String::new(), "Alice".to_string())],
                },
            }],
            dropped_before_seq: 0,
            rev: 1,
        };
        panel.recover_live_events(&window);
        assert_eq!(
            panel.area_unlock_callout(newest_area_unlock(&panel)),
            Some("Cheers Alice!".to_string())
        );
        panel.area_unlock_inc_thanks = "Ty [Name]!".to_string();
        panel.recover_live_events(&window);
        assert_eq!(panel.entries.len(), 1);
        assert_eq!(
            panel.area_unlock_callout(newest_area_unlock(&panel)),
            Some("Ty Alice!".to_string())
        );
    }

    #[test]
    fn crystal_first_callout_uses_one_entry() {
        let mut panel = LiveFeedPanel::new();
        panel.realm_name = Some("Mesa".to_string());
        assert!(panel.push_boss_call(2471, "Mysterious Crystal".to_string()));
        for _ in 0..5 {
            assert!(!panel.push_boss_call(2471, "Mysterious Crystal".to_string()));
        }
        assert_eq!(boss_call_count(&panel), 1);
        let at = std::time::Instant::now() - CRYSTAL_STALE_AFTER;
        let timestamp = Local::now() - chrono::Duration::minutes(5);
        panel.apply_realm_discovery(DiscoveryEvent::CrystalMessage {
            object_id: Some(123),
            notify: false,
            at,
            timestamp,
            packet_seen: false,
            absent_since: None,
        });
        let FeedEntry::BossCall(boss) = &panel.entries[0] else {
            panic!("expected Crystal entry");
        };
        let discovery = boss.discovery.as_ref().unwrap();
        assert!(!discovery.packet_seen);
        assert_eq!(discovery.object_id, Some(123));
        assert_eq!(boss.timestamp, timestamp);
        assert_eq!(discovery.stale_at(), Some(at + CRYSTAL_STALE_AFTER));
        assert!(discovery.stale_at().unwrap() <= std::time::Instant::now());
        assert_eq!(boss_call_count(&panel), 1);
    }

    #[test]
    fn crystal_re_sounds_in_a_new_realm() {
        use crate::processing::realm_discovery::RealmDiscovery;
        use realmhound_core::protocol::data::{ObjectData, ObjectStatusData, WorldPosData};
        use realmhound_core::protocol::packets::UpdatePacket;

        let mut panel = LiveFeedPanel::new();
        let mut tracker = RealmDiscovery::default();
        panel.apply_realm_discovery(tracker.reset(true));
        panel.realm_name = Some("Mesa".to_string());
        let message = tracker.crystal_message(-1).unwrap();
        assert!(matches!(
            &message,
            DiscoveryEvent::CrystalMessage { notify: true, .. }
        ));
        panel.apply_realm_discovery(message);
        assert!(matches!(
            tracker.crystal_message(-1),
            Some(DiscoveryEvent::CrystalMessage { notify: false, .. })
        ));

        let update = realmhound_core::GameEvent::UpdateReceived(
            UpdatePacket {
                pos: WorldPosData { x: 0.0, y: 0.0 },
                level_type: 0,
                tiles: Vec::new(),
                new_objects: vec![ObjectData {
                    object_type: u16::try_from(CRYSTAL_TYPE).unwrap(),
                    status: ObjectStatusData {
                        object_id: 123,
                        pos: WorldPosData { x: 0.0, y: 0.0 },
                        stats: Vec::new(),
                    },
                }],
                drops: Vec::new(),
            },
            0,
        );
        let events = tracker.on_event(&update);
        assert!(matches!(
            events.as_slice(),
            [DiscoveryEvent::Discovered { notify: false, .. }]
        ));
        for event in events {
            panel.apply_realm_discovery(event);
        }
        assert_eq!(boss_call_count(&panel), 1);

        panel.apply_realm_discovery(tracker.reset(true));
        panel.realm_name = Some("Ocean".to_string());
        let events = tracker.on_event(&update);
        assert!(matches!(
            events.as_slice(),
            [DiscoveryEvent::Discovered { notify: true, .. }]
        ));
        for event in events {
            panel.apply_realm_discovery(event);
        }
        assert!(tracker.on_event(&update).is_empty());
        assert!(matches!(
            tracker.crystal_message(123),
            Some(DiscoveryEvent::CrystalMessage { notify: false, .. })
        ));
        assert_eq!(boss_call_count(&panel), 2);
    }

    #[test]
    fn totalia_discovery_adds_a_feed_entry() {
        let mut panel = LiveFeedPanel::new();
        panel.realm_name = Some("Realm".to_string());
        panel.apply_realm_discovery(DiscoveryEvent::Discovered {
            object_id: 259_817,
            object_type: TOTALIA_TYPE,
            notify: true,
            timestamp: Local::now(),
        });
        let FeedEntry::BossCall(boss) = &panel.entries[0] else {
            panic!("expected Totalia entry");
        };
        assert_eq!(boss.boss_id, TOTALIA_TYPE);
        assert_eq!(boss.boss_name, "Totalia the Malevolent");
        assert!(boss.discovery.is_some());
    }

    #[test]
    fn crystal_packet_tracking_overrides_message_staleness() {
        let mut panel = LiveFeedPanel::new();
        panel.realm_name = Some("Mesa".to_string());
        assert!(panel.push_boss_call(2471, "Mysterious Crystal".to_string()));
        let at = std::time::Instant::now() - CRYSTAL_STALE_AFTER;
        if let FeedEntry::BossCall(boss) = &mut panel.entries[0] {
            boss.discovery.as_mut().unwrap().last_message = Some(at);
        }
        let timestamp = Local::now() - chrono::Duration::seconds(10);
        panel.apply_realm_discovery(DiscoveryEvent::Discovered {
            object_id: 123,
            object_type: CRYSTAL_TYPE,
            notify: true,
            timestamp,
        });
        let FeedEntry::BossCall(boss) = &panel.entries[0] else {
            panic!("expected Crystal entry");
        };
        let discovery = boss.discovery.as_ref().unwrap();
        assert!(discovery.packet_seen);
        assert_eq!(discovery.last_message, Some(at));
        assert_eq!(discovery.object_id, Some(123));
        assert_eq!(discovery.stale_at(), None);
        assert_eq!(boss.timestamp, timestamp);

        let removed_at = std::time::Instant::now() - ABSENCE_TIMEOUT;
        panel.apply_realm_discovery(DiscoveryEvent::Removed {
            object_id: 123,
            at: removed_at,
        });
        let message_at = std::time::Instant::now();
        panel.apply_realm_discovery(DiscoveryEvent::CrystalMessage {
            object_id: Some(123),
            notify: false,
            at: message_at,
            timestamp: Local::now(),
            packet_seen: true,
            absent_since: Some(removed_at),
        });
        assert!(!panel.push_boss_call(2471, "Mysterious Crystal".to_string()));
        let FeedEntry::BossCall(boss) = &panel.entries[0] else {
            panic!("expected Crystal entry");
        };
        let discovery = boss.discovery.as_ref().unwrap();
        assert!(discovery.packet_seen);
        assert_eq!(discovery.absent_since, Some(removed_at));
        assert!(discovery.stale_at().unwrap() <= std::time::Instant::now());
        assert!(discovery.last_message.unwrap() >= message_at);
        assert!(discovery.stopped_elapsed.is_none());

        panel.apply_realm_discovery(DiscoveryEvent::Discovered {
            object_id: 123,
            object_type: CRYSTAL_TYPE,
            notify: true,
            timestamp: Local::now(),
        });
        let FeedEntry::BossCall(boss) = &panel.entries[0] else {
            panic!("expected Crystal entry");
        };
        let discovery = boss.discovery.as_ref().unwrap();
        assert_eq!(discovery.stale_at(), None);
        assert_eq!(boss_call_count(&panel), 1);
    }

    #[test]
    fn crystal_deactivates_on_disconnect() {
        let mut panel = LiveFeedPanel::new();
        panel.realm_name = Some("Mesa".to_string());
        assert!(panel.push_boss_call(2471, "Mysterious Crystal".to_string()));
        panel.clear_realm_state();
        let FeedEntry::BossCall(boss) = &panel.entries[0] else {
            panic!("expected Crystal entry");
        };
        let discovery = boss.discovery.as_ref().unwrap();
        assert_ne!(discovery.scope, panel.discovery_scope);
        assert!(discovery.stopped_elapsed.is_some());
    }

    #[test]
    fn distinct_boss_callouts_are_kept() {
        let mut panel = LiveFeedPanel::new();
        panel.push_boss_call(22128, "Beer God".to_string());
        panel.push_boss_call(22129, "Grand Sphinx".to_string());
        // Different bosses must each produce their own callout.
        assert_eq!(boss_call_count(&panel), 2);
    }

    #[test]
    fn recovered_boss_calls_use_original_context_for_rows_and_deduplication() {
        use crate::processing::contract::{LiveEventEntry, LiveEventView};
        let mut panel = LiveFeedPanel::new();
        panel.server_name = Some("Server A".into());
        panel.realm_name = Some("Realm A".into());
        panel.push_boss_call(22128, "Beer God".into());
        let at = Utc::now();
        for (seq, realm) in [(1, "Realm B"), (2, "Realm C"), (3, "Realm B")] {
            panel.apply_live_event(&LiveEventEntry {
                seq,
                at,
                event: LiveEventView::BossCall {
                    boss_id: 22128,
                    name: "Beer God".into(),
                    server_name: Some("Server B".into()),
                    realm_name: Some(realm.into()),
                },
            });
        }
        assert_eq!(boss_call_count(&panel), 3);
        let origins: Vec<_> = panel
            .entries
            .iter()
            .filter_map(|entry| {
                if let FeedEntry::BossCall(boss) = entry {
                    Some((boss.server_name.as_deref(), boss.realm_name.as_deref()))
                } else {
                    None
                }
            })
            .collect();
        assert_eq!(
            origins,
            vec![
                (Some("Server B"), Some("Realm C")),
                (Some("Server B"), Some("Realm B")),
                (Some("Server A"), Some("Realm A")),
            ]
        );
        assert_eq!(panel.server_name.as_deref(), Some("Server A"));
        assert_eq!(panel.realm_name.as_deref(), Some("Realm A"));
    }

    #[test]
    fn new_alien_wave_expires_previous_waves_in_same_realm() {
        let mut panel = LiveFeedPanel::new();
        panel.realm_name = Some("Mesa".to_string());
        assert!(panel.push_boss_call(1, "Alien Invasion Adept - Wave 1".to_string()));
        assert!(panel.push_boss_call(2, "Alien Invasion Adept - Wave 2".to_string()));
        let waves: Vec<&BossCallEntry> = panel
            .entries
            .iter()
            .filter_map(|e| match e {
                FeedEntry::BossCall(b) => Some(b),
                _ => None,
            })
            .collect();
        assert_eq!(waves.len(), 2);
        // Newest-first: Wave 2 active, Wave 1 expired.
        assert_eq!(waves[0].boss_name, "Alien Invasion Adept - Wave 2");
        assert!(!waves[0].expired);
        assert_eq!(waves[1].boss_name, "Alien Invasion Adept - Wave 1");
        assert!(waves[1].expired);
    }

    #[test]
    fn alien_wave_in_a_different_realm_does_not_expire_prior_realm() {
        let mut panel = LiveFeedPanel::new();
        panel.realm_name = Some("Mesa".to_string());
        assert!(panel.push_boss_call(1, "Alien Invasion Adept - Wave 1".to_string()));
        // A wave in a different realm must not expire Mesa's Wave 1.
        panel.realm_name = Some("Ocean".to_string());
        assert!(panel.push_boss_call(2, "Alien Invasion Adept - Wave 2".to_string()));
        let wave1 = panel
            .entries
            .iter()
            .find_map(|e| match e {
                FeedEntry::BossCall(b) if b.boss_name.ends_with("Wave 1") => Some(b),
                _ => None,
            })
            .unwrap();
        assert!(!wave1.expired);
    }

    #[test]
    fn repeated_boss_callout_deduped_within_realm() {
        let mut panel = LiveFeedPanel::new();
        panel.realm_name = Some("Mesa".to_string());
        assert!(panel.push_boss_call(22128, "Beer God".to_string()));
        assert!(!panel.push_boss_call(22128, "Beer God".to_string()));
        assert!(!panel.push_boss_call(22129, "Beer God".to_string()));
        assert_eq!(boss_call_count(&panel), 1);
        panel.apply_realm_discovery(DiscoveryEvent::CrystalMessage {
            object_id: Some(123),
            notify: true,
            at: std::time::Instant::now() - std::time::Duration::from_secs(6),
            timestamp: Local::now() - BOSS_CALL_DEDUP_WINDOW - chrono::Duration::seconds(1),
            packet_seen: false,
            absent_since: None,
        });
        assert!(!panel.push_boss_call(22128, "Beer God".to_string()));
        assert_eq!(boss_call_count(&panel), 2);
        // Same boss in a different realm is a new sighting.
        panel.realm_name = Some("Ocean".to_string());
        assert!(panel.push_boss_call(22128, "Beer God".to_string()));
        assert_eq!(boss_call_count(&panel), 3);
    }

    #[test]
    fn repeatable_encounter_respawn_after_window_re_notifies() {
        // A fast, repeatable encounter (Skull Shrine) that respawns after the
        // short dedup window must notify again -- the previous long window
        // silently swallowed genuine new spawns.
        let mut panel = LiveFeedPanel::new();
        panel.realm_name = Some("Mesa".to_string());
        assert!(panel.push_boss_call(22003, "Skull Shrine".to_string()));
        assert_eq!(boss_call_count(&panel), 1);
        // Age the stored callout just past the dedup window.
        let aged = Local::now() - BOSS_CALL_DEDUP_WINDOW - chrono::Duration::seconds(1);
        for entry in &mut panel.entries {
            if let FeedEntry::BossCall(call) = entry {
                call.timestamp = aged;
            }
        }
        // The next spawn of the same shrine in the same realm is a fresh sighting.
        assert!(panel.push_boss_call(22003, "Skull Shrine".to_string()));
        assert_eq!(boss_call_count(&panel), 2);
    }

    #[test]
    fn build_event_body_crystal_uses_short_name() {
        // Mysterious Crystal's short name is "cry".
        let panel = LiveFeedPanel::new();
        let boss = BossCallEntry::new(2471, "Mysterious Crystal".to_string(), None, None);
        assert_eq!(panel.build_event_body(&boss), "cry");
        // With default settings (call for party, event join = none), the
        // assembled callout is "/p cry" regardless of realm info.
        assert_eq!(
            panel.assemble_callout(
                &panel.build_event_body(&boss),
                boss.server_name.as_deref(),
                boss.realm_name.as_deref(),
                panel.event_join_position
            ),
            "/p cry"
        );
    }

    #[test]
    fn build_event_body_unknown_boss_falls_back_to_full_name() {
        let panel = LiveFeedPanel::new();
        let boss = BossCallEntry::new(22128, "Some Unknown Boss".to_string(), None, None);
        assert_eq!(panel.build_event_body(&boss), "Some Unknown Boss");
        assert_eq!(
            panel.assemble_callout(
                &panel.build_event_body(&boss),
                boss.server_name.as_deref(),
                boss.realm_name.as_deref(),
                panel.event_join_position
            ),
            "/p Some Unknown Boss"
        );
    }

    #[test]
    fn assemble_callout_honors_party_server_and_join_settings() {
        use realmhound_core::settings::{JoinPosition, LiveFeedSettings};
        let mut panel = LiveFeedPanel::new();
        panel.set_server_name("USMidWest2".to_string());

        // Dungeon join defaults to end: /p + end join, server off.
        assert_eq!(
            panel.assemble_callout(
                "rav rot",
                panel.server_name.as_deref(),
                panel.realm_name.as_deref(),
                panel.dungeon_join_position
            ),
            "/p rav rot j"
        );

        // Server name on: short code is inserted after /p (and after any
        // beginning join).
        panel.apply_live_feed_settings(&LiveFeedSettings {
            include_server_name: true,
            ..Default::default()
        });
        assert_eq!(
            panel.assemble_callout(
                "rav rot",
                panel.server_name.as_deref(),
                panel.realm_name.as_deref(),
                panel.dungeon_join_position
            ),
            "/p USMW2 rav rot j"
        );

        // Join at beginning, right after /p.
        panel.apply_live_feed_settings(&LiveFeedSettings {
            include_server_name: true,
            dungeon_join_position: JoinPosition::Beginning,
            ..Default::default()
        });
        assert_eq!(
            panel.assemble_callout(
                "rav rot",
                panel.server_name.as_deref(),
                panel.realm_name.as_deref(),
                panel.dungeon_join_position
            ),
            "/p j USMW2 rav rot"
        );

        // No party prefix, no join marker.
        panel.apply_live_feed_settings(&LiveFeedSettings {
            call_for_party: false,
            dungeon_join_position: JoinPosition::None,
            ..Default::default()
        });
        assert_eq!(
            panel.assemble_callout(
                "rav rot",
                panel.server_name.as_deref(),
                panel.realm_name.as_deref(),
                panel.dungeon_join_position
            ),
            "rav rot"
        );

        // Realm name on: inserted after server name.
        panel.realm_name = Some("Medusa".to_string());
        panel.apply_live_feed_settings(&LiveFeedSettings {
            include_server_name: true,
            include_realm_name: true,
            ..Default::default()
        });
        assert_eq!(
            panel.assemble_callout(
                "rav rot",
                panel.server_name.as_deref(),
                panel.realm_name.as_deref(),
                panel.dungeon_join_position
            ),
            "/p USMW2 Medusa rav rot j"
        );

        // Realm name on without server name.
        panel.apply_live_feed_settings(&LiveFeedSettings {
            include_realm_name: true,
            ..Default::default()
        });
        assert_eq!(
            panel.assemble_callout(
                "rav rot",
                panel.server_name.as_deref(),
                panel.realm_name.as_deref(),
                panel.dungeon_join_position
            ),
            "/p Medusa rav rot j"
        );
    }

    fn dungeon_count(panel: &LiveFeedPanel) -> usize {
        panel
            .entries
            .iter()
            .filter(|e| matches!(e, FeedEntry::Dungeon(_)))
            .count()
    }

    /// Display names of a dungeon entry's modifier chips, in callout order.
    fn chip_names(entry: &DungeonEntry) -> Vec<String> {
        entry.mods.iter().map(|chip| chip.name.clone()).collect()
    }

    #[test]
    fn prettify_modifier_formats_tokens() {
        assert_eq!(modifier_chips::prettify_modifier("CHEF"), "Chef");
        assert_eq!(
            modifier_chips::prettify_modifier("SOUVENIR_1"),
            "Souvenir 1"
        );
        assert_eq!(
            modifier_chips::prettify_modifier("PETCOLLECTOR"),
            "Petcollector"
        );
    }

    #[test]
    fn format_dungeon_name_resolves_and_falls_back() {
        // Known localization key resolved via portal map.
        assert_eq!(format_dungeon_name("{s.wine_cellar}"), "Wine Cellar");
        // Unknown localization key falls back to stripped + title-cased form.
        assert_eq!(format_dungeon_name("{s.spider_den}"), "Spider Den");
        // Already-readable names pass through unchanged.
        assert_eq!(format_dungeon_name("The Shatters"), "The Shatters");
    }

    #[test]
    fn push_dungeon_computes_loot_bonus_and_display_names() {
        let _assets = crate::test_support::modifier_assets();
        let mut panel = LiveFeedPanel::new();
        panel.push_dungeon(
            1,
            "Snake Pit",
            &["LOOTING".to_string(), "REWARDING".to_string()],
            Some("S".to_string()),
        );
        match panel.entries.front().unwrap() {
            FeedEntry::Dungeon(d) => {
                assert_eq!(
                    chip_names(d),
                    vec!["Looting".to_string(), "Rewarding".to_string()]
                );
                assert_eq!(d.loot_bonus, 75);
            }
            other => panic!("Expected Dungeon entry, got {:?}", other),
        }
    }

    #[test]
    fn push_dungeon_sets_map_seed_and_starts_run_timer_unfrozen() {
        let mut panel = LiveFeedPanel::new();
        panel.push_dungeon(7, "Snake Pit", &[], None);
        match panel.entries.front().unwrap() {
            FeedEntry::Dungeon(d) => {
                assert_eq!(d.map_seed, 7);
                assert!(d.frozen_elapsed_ms.is_none(), "run timer starts live");
            }
            other => panic!("Expected Dungeon entry, got {:?}", other),
        }
    }

    #[test]
    fn apply_dungeon_freeze_settles_matching_seed_only() {
        let mut panel = LiveFeedPanel::new();
        panel.push_dungeon(11, "Snake Pit", &[], None);
        // A non-matching seed leaves the row ticking.
        panel.apply_dungeon_freeze(999, 4_000);
        match panel.entries.front().unwrap() {
            FeedEntry::Dungeon(d) => assert!(d.frozen_elapsed_ms.is_none()),
            other => panic!("Expected Dungeon entry, got {:?}", other),
        }
        // The matching seed settles the timer to the committed value.
        panel.apply_dungeon_freeze(11, 4_000);
        match panel.entries.front().unwrap() {
            FeedEntry::Dungeon(d) => assert_eq!(d.frozen_elapsed_ms, Some(4_000)),
            other => panic!("Expected Dungeon entry, got {:?}", other),
        }
    }

    #[test]
    fn feed_current_restores_the_map_context() {
        use crate::processing::contract::{FeedCurrent, FeedLocation};
        let mut panel = LiveFeedPanel::new();
        panel.apply_feed_current(&FeedCurrent {
            server_name: Some("EUWest".to_string()),
            location: Some(FeedLocation {
                display_name: "Snake Pit".to_string(),
                realm_name: "Medusa".to_string(),
                current_realm_score: 40,
                max_realm_score: 100,
                is_dungeon: true,
            }),
            realm_name: Some("Medusa".to_string()),
            realm_score: Some((41, 100)),
            realm_closed: false,
            is_seasonal: Some(true),
            dust: None,
            discoveries: Vec::new(),
            map_is_realm: false,
            left_from_realm: false,
            map_is_hub: false,
            left_from_hub: false,
            ..FeedCurrent::default()
        });
        assert_eq!(panel.server_name.as_deref(), Some("EUWest"));
        assert_eq!(panel.realm_name.as_deref(), Some("Medusa"));
        assert_eq!(panel.realm_score, Some((41, 100)));
        assert!(panel.currently_in_dungeon);
    }

    #[test]
    fn feed_current_reconciliation_does_not_create_connection_hints() {
        use crate::processing::contract::{FeedCurrent, FeedLocation};
        let mut panel = LiveFeedPanel::new();
        panel.update_location("Realm", "NexusPortal.Medusa", 40, 100);
        panel.update_location("Snake Pit", "NexusPortal.Medusa", 0, 0);
        panel.pending_portal_spawn = Some(std::time::Instant::now());
        panel.push_dungeon(42, "Snake Pit", &[], None);
        let current = FeedCurrent {
            server_name: Some("EUWest".into()),
            realm_name: Some("Medusa".into()),
            realm_score: Some((40, 100)),
            is_score_stale: true,
            location: Some(FeedLocation {
                display_name: "Snake Pit".into(),
                realm_name: "NexusPortal.Medusa".into(),
                current_realm_score: 0,
                max_realm_score: 0,
                is_dungeon: true,
            }),
            ..Default::default()
        };
        panel.apply_feed_current(&current);
        panel.apply_feed_current(&current);
        assert_eq!(panel.realm_name.as_deref(), Some("Medusa"));
        assert_eq!(panel.get_score_percent(), Some(40));
        assert!(panel.is_score_stale);
        assert!(panel.hub_host_hint.is_none());
        assert!(
            matches!(panel.entries.front(), Some(FeedEntry::Dungeon(d)) if !d.entered_from_nexus)
        );
    }

    #[test]
    fn feed_current_preserves_expired_castle_deadline_and_clears_it_on_exit() {
        use crate::processing::contract::FeedCurrent;
        let mut panel = LiveFeedPanel::new();
        let deadline = std::time::Instant::now() - std::time::Duration::from_secs(1);
        panel.apply_feed_current(&FeedCurrent {
            realm_closed: true,
            castle_deadline: Some(deadline),
            ..Default::default()
        });
        assert_eq!(panel.castle_timer_expires_at, Some(deadline));
        assert_eq!(
            panel.castle_timer_remaining(std::time::Instant::now()),
            Some(std::time::Duration::ZERO)
        );
        panel.apply_feed_current(&FeedCurrent::default());
        assert!(!panel.realm_closed);
        assert!(panel.castle_timer_expires_at.is_none());
    }

    #[test]
    fn feed_current_restores_discovery_without_changing_another_scope() {
        use crate::processing::contract::{DiscoveryState, FeedCurrent};
        let mut panel = LiveFeedPanel::new();
        let message_at = std::time::Instant::now() - std::time::Duration::from_secs(100);
        let timestamp = Local::now() - chrono::Duration::seconds(100);
        panel.discovery_scope = 1;
        panel.apply_realm_discovery(DiscoveryEvent::CrystalMessage {
            object_id: Some(7),
            notify: false,
            at: message_at,
            timestamp,
            packet_seen: true,
            absent_since: None,
        });
        let current = FeedCurrent {
            discovery_scope: 2,
            discovery_reset_at: Some(message_at + std::time::Duration::from_secs(20)),
            discoveries: vec![DiscoveryState {
                scope: 2,
                object_id: Some(7),
                object_type: CRYSTAL_TYPE,
                timestamp,
                present: false,
                defeated: true,
                packet_seen: true,
                absent_since: Some(message_at + std::time::Duration::from_secs(15)),
                last_message: Some(message_at),
                defeated_at: Some(message_at + std::time::Duration::from_secs(10)),
            }],
            ..Default::default()
        };
        panel.apply_feed_current(&current);
        panel.apply_feed_current(&current);
        assert_eq!(
            panel.entries.len(),
            2,
            "reconciliation must not duplicate rows"
        );
        let discoveries: Vec<_> = panel
            .entries
            .iter()
            .filter_map(|entry| {
                if let FeedEntry::BossCall(boss) = entry {
                    boss.discovery.as_ref()
                } else {
                    None
                }
            })
            .collect();
        let restored = discoveries.iter().find(|d| d.scope == 2).unwrap();
        assert!(restored.defeated);
        assert_eq!(
            restored.message_elapsed(),
            Some(std::time::Duration::from_secs(10))
        );
        assert_eq!(restored.absent_since, current.discoveries[0].absent_since);
        let historical = discoveries.iter().find(|d| d.scope == 1).unwrap();
        assert!(!historical.defeated);
        assert_eq!(
            historical.message_elapsed(),
            Some(std::time::Duration::from_secs(20))
        );
    }

    #[test]
    fn recovered_dungeon_keeps_its_original_deadline() {
        use crate::processing::contract::{LiveEventEntry, LiveEventView};
        let mut panel = LiveFeedPanel::new();
        panel.apply_live_event(&LiveEventEntry {
            seq: 1,
            at: chrono::Utc::now() - chrono::Duration::seconds(60),
            event: LiveEventView::Dungeon {
                fp: 3,
                display_name: "Snake Pit".to_string(),
                modifiers: Vec::new(),
                grade: None,
                origin: Default::default(),
            },
        });
        match panel.entries.front().unwrap() {
            FeedEntry::Dungeon(entry) => assert!(
                entry.remaining(std::time::Instant::now()).is_zero(),
                "a dungeon recovered after its window must stay closed"
            ),
            other => panic!("Expected Dungeon entry, got {:?}", other),
        }
    }

    #[test]
    fn recovered_leave_freezes_the_run_at_the_leave_time() {
        use crate::processing::contract::{LiveEventEntry, LiveEventView};
        let mut panel = LiveFeedPanel::new();
        let entered = chrono::Utc::now() - chrono::Duration::seconds(3_600);
        panel.apply_live_event(&LiveEventEntry {
            seq: 1,
            at: entered,
            event: LiveEventView::Dungeon {
                fp: 5,
                display_name: "Snake Pit".to_string(),
                modifiers: Vec::new(),
                grade: None,
                origin: Default::default(),
            },
        });
        panel.apply_live_event(&LiveEventEntry {
            seq: 2,
            at: entered + chrono::Duration::seconds(10),
            event: LiveEventView::DungeonLeft,
        });
        match panel.entries.front().unwrap() {
            FeedEntry::Dungeon(entry) => {
                let frozen = entry.frozen_elapsed_ms.expect("run is settled");
                assert!(
                    (9_900..=10_100).contains(&frozen),
                    "the fallback duration ends at the leave event, not at paint time: {frozen}ms"
                );
                assert!(entry.remaining(std::time::Instant::now()).is_zero());
            }
            other => panic!("Expected Dungeon entry, got {:?}", other),
        }
    }

    #[test]
    fn freeze_before_the_row_is_applied_when_it_arrives() {
        let mut panel = LiveFeedPanel::new();
        // The run ended before the row was recovered from the worker window.
        panel.apply_dungeon_freeze(42, 12_000);
        panel.push_dungeon(42, "Snake Pit", &[], None);
        match panel.entries.front().unwrap() {
            FeedEntry::Dungeon(d) => assert_eq!(d.frozen_elapsed_ms, Some(12_000)),
            other => panic!("Expected Dungeon entry, got {:?}", other),
        }
    }

    #[test]
    fn format_run_timer_uses_mmss_then_hhmmss() {
        use std::time::Duration;
        assert_eq!(format_run_timer(Duration::from_secs(5)), "0:05");
        assert_eq!(format_run_timer(Duration::from_secs(92)), "1:32");
        assert_eq!(format_run_timer(Duration::from_secs(3_661)), "1:01:01");
    }

    #[test]
    fn dungeon_bonus_tooltip_orders_loot_dust_xp() {
        let _assets = crate::test_support::modifier_assets();
        let (mods, ov) = test_callout_inputs();
        let params = test_params(&mods, &ov);
        let entry = DungeonEntry::new(
            "Snake Pit".to_string(),
            None,
            &["REWARDING".to_string(), "WEAKBOSS_3".to_string()],
            None,
            &params,
            None,
            None,
            None,
            std::time::Instant::now(),
            false,
        );
        // Rewarding (25/25/25) + Weak Boss III (xp 15, loot 1, dust 3).
        let tooltip = LiveFeedPanel::dungeon_bonus_tooltip(&entry).expect("has bonuses");
        assert_eq!(
            tooltip,
            "Loot bonus: +26%\nDust bonus: +28%\nXP bonus: +40%"
        );
    }

    #[test]
    fn dungeon_bonus_tooltip_none_when_all_zero() {
        let (mods, ov) = test_callout_inputs();
        let params = test_params(&mods, &ov);
        let entry = DungeonEntry::new(
            "Snake Pit".to_string(),
            None,
            &["UNKNOWN_MOD".to_string()],
            None,
            &params,
            None,
            None,
            None,
            std::time::Instant::now(),
            false,
        );
        assert!(LiveFeedPanel::dungeon_bonus_tooltip(&entry).is_none());
    }

    #[test]
    fn push_dungeon_resolves_reworked_token_display_name() {
        let _assets = crate::test_support::modifier_assets();
        let mut panel = LiveFeedPanel::new();
        panel.push_dungeon(
            1,
            "Snake Pit",
            &["WEAKBOSS_3".to_string()],
            Some("C".to_string()),
        );
        match panel.entries.front().unwrap() {
            FeedEntry::Dungeon(d) => {
                assert_eq!(chip_names(d), vec!["Weak Boss III".to_string()]);
                assert_eq!(d.loot_bonus, 1);
            }
            other => panic!("Expected Dungeon entry, got {:?}", other),
        }
    }

    #[test]
    fn push_dungeon_records_modifiers_and_grade() {
        let _assets = crate::test_support::modifier_assets();
        let mut panel = LiveFeedPanel::new();
        panel.push_dungeon(
            1,
            "Spider Den",
            &["CHEF".to_string(), "SOUVENIR_1".to_string()],
            Some("S".to_string()),
        );
        assert_eq!(dungeon_count(&panel), 1);
        match panel.entries.front().unwrap() {
            FeedEntry::Dungeon(d) => {
                assert_eq!(d.dungeon_name, "Spider Den");
                assert_eq!(
                    chip_names(d),
                    vec!["Chef".to_string(), "Souvenir I (Legacy)".to_string()]
                );
                assert_eq!(d.grade, Some("S".to_string()));
                assert_eq!(d.loot_bonus, 0);
            }
            other => panic!("Expected Dungeon entry, got {:?}", other),
        }
    }

    #[test]
    fn push_dungeon_populates_mod_chips_and_outline() {
        let _assets = crate::test_support::modifier_assets();
        let mut panel = LiveFeedPanel::new();
        // Dimitus drives a golden outline; chips carry per-mod type + danger.
        panel.push_dungeon(
            1,
            "Snake Pit",
            &["DIMITUS".to_string(), "EXPOSED_1".to_string()],
            None,
        );
        match panel.entries.front().unwrap() {
            FeedEntry::Dungeon(d) => {
                assert_eq!(d.outline, OutlineKind::Golden);
                assert_eq!(d.mods.len(), 2);
                let dimitus = &d.mods[0];
                assert!(dimitus.is_dimitus);
                assert_eq!(dimitus.mod_type, ModType::Unique);
                assert_eq!(dimitus.danger, ModDanger::Golden);
                let exposed = &d.mods[1];
                assert!(!exposed.is_dimitus);
                assert_eq!(exposed.danger, ModDanger::Red);
            }
            other => panic!("Expected Dungeon entry, got {:?}", other),
        }
    }

    #[test]
    fn push_dungeon_dedups_consecutive_identical() {
        let mut panel = LiveFeedPanel::new();
        panel.push_dungeon(1, "Spider Den", &["CHEF".to_string()], None);
        panel.push_dungeon(1, "Spider Den", &["CHEF".to_string()], None);
        assert_eq!(dungeon_count(&panel), 1);

        // A different dungeon (or different modifiers) is kept.
        panel.push_dungeon(1, "Spider Den", &["GENEROUS".to_string()], None);
        assert_eq!(dungeon_count(&panel), 2);
    }

    #[test]
    fn push_dungeon_dedup_survives_intervening_entries() {
        let mut panel = LiveFeedPanel::new();
        panel.push_dungeon(1, "Spider Den", &["CHEF".to_string()], None);
        // A non-dungeon entry arrives at the front before a duplicate MapInfo.
        panel.push_kick_alert("Cheater".to_string());
        panel.push_dungeon(1, "Spider Den", &["CHEF".to_string()], None);
        // Still deduped because we track a signature, not just the front entry.
        assert_eq!(dungeon_count(&panel), 1);
    }

    #[test]
    fn clearing_signature_allows_reentry_entry() {
        let mut panel = LiveFeedPanel::new();
        panel.push_dungeon(1, "Spider Den", &["CHEF".to_string()], None);
        // Player leaves the dungeon (enters a hub/realm).
        panel.clear_dungeon_signature();
        // Re-entering the same dungeon produces a fresh entry.
        panel.push_dungeon(1, "Spider Den", &["CHEF".to_string()], None);
        assert_eq!(dungeon_count(&panel), 2);
    }

    #[test]
    fn entering_new_dungeon_expires_prior_active_entry() {
        let mut panel = LiveFeedPanel::new();
        panel.push_dungeon(1, "Spider Den", &["CHEF".to_string()], None);
        panel.push_dungeon(2, "Snake Pit", &["CHEF".to_string()], None);
        let now = std::time::Instant::now();
        let dungeons: Vec<&DungeonEntry> = panel
            .entries
            .iter()
            .filter_map(|e| match e {
                FeedEntry::Dungeon(d) => Some(d),
                _ => None,
            })
            .collect();
        assert_eq!(dungeons.len(), 2);
        // Newest at front: Snake Pit still joinable, Spider Den now expired.
        assert!(!dungeons[0].remaining(now).is_zero());
        assert!(dungeons[1].remaining(now).is_zero());
    }

    #[test]
    fn deactivate_active_dungeons_expires_entries() {
        let mut panel = LiveFeedPanel::new();
        panel.push_dungeon(1, "Spider Den", &["CHEF".to_string()], None);
        panel.deactivate_active_dungeons();
        let now = std::time::Instant::now();
        match panel.entries.front().unwrap() {
            FeedEntry::Dungeon(d) => assert!(d.remaining(now).is_zero()),
            other => panic!("Expected Dungeon entry, got {:?}", other),
        }
    }

    #[test]
    fn dungeon_at_full_score_before_realm_close_is_deactivated() {
        // A dungeon entered while the realm reads 100% but before the
        // RealmClosed packet arrives can't be joined, so it starts expired.
        let mut panel = LiveFeedPanel::new();
        panel.update_location("Realm of the Mad God", "NexusPortal.Medusa", 1000, 1000);
        assert_eq!(panel.get_score_percent(), Some(100));
        assert!(!panel.realm_closed);
        panel.push_dungeon(1, "Snake Pit", &[], None);
        let now = std::time::Instant::now();
        match panel.entries.front().unwrap() {
            FeedEntry::Dungeon(d) => assert!(d.remaining(now).is_zero()),
            other => panic!("Expected Dungeon entry, got {:?}", other),
        }
    }

    #[test]
    fn key_dungeon_after_realm_close_stays_callable() {
        // Once the realm has closed and the Oryx endgame begins, a
        // dungeon opened with a key inside the castle areas must stay callable
        // even though the stale realm score still reads 100% (CLOSED).
        let mut panel = LiveFeedPanel::new();
        panel.update_location("Realm of the Mad God", "NexusPortal.Medusa", 500, 1000);
        panel.force_realm_closed();
        assert_eq!(
            panel.get_score_percent(),
            Some(100),
            "realm should read CLOSED"
        );
        assert!(panel.realm_closed);
        panel.push_dungeon(1, "Snake Pit", &[], None);
        let now = std::time::Instant::now();
        match panel.entries.front().unwrap() {
            FeedEntry::Dungeon(d) => {
                assert!(
                    !d.remaining(now).is_zero(),
                    "key dungeon after close must be callable"
                )
            }
            other => panic!("Expected Dungeon entry, got {:?}", other),
        }
    }

    #[test]
    fn court_dungeon_after_realm_close_stays_callable() {
        // The Court of Oryx dungeons (Encore, Reef, Thicket,
        // Shaitan, High Tech Terror) are joinable and must stay callable after
        // the realm closes, even though they aren't opened with a key.
        let mut panel = LiveFeedPanel::new();
        panel.update_location("Realm of the Mad God", "NexusPortal.Medusa", 500, 1000);
        panel.force_realm_closed();
        let now = std::time::Instant::now();
        for (i, name) in ["Encore", "Reef", "Thicket", "Shaitan", "High Tech Terror"]
            .iter()
            .enumerate()
        {
            panel.push_dungeon(i as i32, name, &[], None);
            match panel.entries.front().unwrap() {
                FeedEntry::Dungeon(d) => {
                    assert!(
                        !d.remaining(now).is_zero(),
                        "{name} must be callable after close"
                    )
                }
                other => panic!("Expected Dungeon entry, got {:?}", other),
            }
        }
    }

    #[test]
    fn entering_new_realm_clears_realm_closed_latch() {
        // Diving into a fresh realm after a close re-arms the pre-close
        // deactivation behavior.
        let mut panel = LiveFeedPanel::new();
        panel.update_location("Realm of the Mad God", "NexusPortal.Medusa", 500, 1000);
        panel.force_realm_closed();
        assert!(panel.realm_closed);
        panel.update_location("Realm of the Mad God", "NexusPortal.Svalinn", 200, 1000);
        assert!(!panel.realm_closed);
    }

    #[test]
    fn nexus_clears_realm_closed_latch() {
        let mut panel = LiveFeedPanel::new();
        panel.update_location("Realm of the Mad God", "NexusPortal.Medusa", 500, 1000);
        panel.force_realm_closed();
        assert!(panel.realm_closed);
        panel.update_location("Nexus", "Nexus", -1, -1);
        assert!(!panel.realm_closed);
    }

    /// A panel sitting in a realm at `current / max` score, mirroring what
    /// MapInfo leaves behind on realm entry.
    fn panel_in_realm(realm: &str, current: i32, max: i32) -> LiveFeedPanel {
        let mut panel = LiveFeedPanel::new();
        panel.update_location(
            "Realm of the Mad God",
            &format!("NexusPortal.{realm}"),
            current,
            max,
        );
        panel
    }

    /// The callout of the newest dungeon entry, if it has one.
    fn newest_callout(panel: &LiveFeedPanel) -> Option<String> {
        match panel.entries.front() {
            Some(FeedEntry::Dungeon(d)) => d.callout.clone(),
            other => panic!("Expected Dungeon entry, got {:?}", other),
        }
    }

    /// Mirror the MapChanged sequence of entering `dungeon` through a portal:
    /// the dungeon's own MapInfo reports no realm score, and the call is made
    /// after that map change, as `handle_event` does. The map the portal was
    /// opened on must already be established with
    /// [`LiveFeedPanel::update_location`].
    fn enter_dungeon(panel: &mut LiveFeedPanel, fp: i32, dungeon: &str) {
        let realm_field = format!(
            "NexusPortal.{}",
            panel.realm_name.clone().unwrap_or_default()
        );
        panel.update_location(dungeon, &realm_field, 0, 0);
        panel.push_dungeon(fp, dungeon, &[], None);
    }

    #[test]
    fn realm_status_names_the_realm_a_dungeon_was_entered_from() {
        let _assets = crate::test_support::modifier_assets();
        // Portal entry from a realm at 74%: the score is named (threshold 50).
        let mut panel = panel_in_realm("Medusa", 74, 100);
        panel.realm_status = realmhound_core::settings::RealmStatusMode::Score;
        panel.realm_status_threshold = 50;
        panel.pending_portal_spawn = Some(std::time::Instant::now());
        enter_dungeon(&mut panel, 1, "Snake Pit");
        assert_eq!(
            newest_callout(&panel).as_deref(),
            Some("snake in 74% realm")
        );

        // Below the threshold nothing is appended.
        let mut panel = panel_in_realm("Medusa", 20, 100);
        panel.realm_status = realmhound_core::settings::RealmStatusMode::Score;
        panel.realm_status_threshold = 50;
        panel.pending_portal_spawn = Some(std::time::Instant::now());
        enter_dungeon(&mut panel, 1, "Snake Pit");
        assert_eq!(newest_callout(&panel).as_deref(), Some("snake"));

        // A closing realm is called as such past 90%.
        let mut panel = panel_in_realm("Medusa", 95, 100);
        panel.realm_status = realmhound_core::settings::RealmStatusMode::Closing;
        panel.pending_portal_spawn = Some(std::time::Instant::now());
        enter_dungeon(&mut panel, 1, "Spider Den");
        assert_eq!(
            newest_callout(&panel).as_deref(),
            Some("sden in a closing realm")
        );

        // Off by default: no realm is named.
        let mut panel = panel_in_realm("Medusa", 95, 100);
        panel.pending_portal_spawn = Some(std::time::Instant::now());
        enter_dungeon(&mut panel, 1, "Spider Den");
        assert_eq!(newest_callout(&panel).as_deref(), Some("sden"));
    }

    #[test]
    fn opened_in_nexus_names_the_nexus_a_dungeon_was_opened_in() {
        let _assets = crate::test_support::modifier_assets();

        // Portal entry from the Nexus (the portal spawned there and we used it):
        // off by default, so the call stays bare.
        let mut panel = LiveFeedPanel::new();
        panel.update_location("Nexus", "Nexus", 0, 0);
        panel.pending_portal_spawn = Some(std::time::Instant::now());
        enter_dungeon(&mut panel, 1, "Snake Pit");
        assert_eq!(newest_callout(&panel).as_deref(), Some("snake"));

        // Setting on: the Nexus is named.
        let mut panel = LiveFeedPanel::new();
        panel.update_location("Nexus", "Nexus", 0, 0);
        panel.nexus_marker = NexusMarker::InNexus;
        panel.pending_portal_spawn = Some(std::time::Instant::now());
        enter_dungeon(&mut panel, 1, "Snake Pit");
        assert_eq!(newest_callout(&panel).as_deref(), Some("snake in nexus"));

        // Party call join while in the Nexus (no portal of ours, no realm in
        // play) is the same origin: the dungeon's MapInfo follows the Nexus with
        // no observed portal spawn, so only the estimated window applies.
        let mut panel = LiveFeedPanel::new();
        panel.update_location("Nexus", "Nexus", 0, 0);
        panel.nexus_marker = NexusMarker::InNexus;
        panel.update_location("Snake Pit", "NexusPortal.", 0, 0);
        panel.push_dungeon(2, "Snake Pit", &[], None);
        assert_eq!(newest_callout(&panel).as_deref(), Some("snake in nexus"));

        // A dungeon entered from a realm is never a Nexus entry, even with the
        // realm-status suffix off.
        let mut panel = panel_in_realm("Medusa", 20, 100);
        panel.nexus_marker = NexusMarker::InNexus;
        panel.pending_portal_spawn = Some(std::time::Instant::now());
        enter_dungeon(&mut panel, 1, "Snake Pit");
        assert_eq!(newest_callout(&panel).as_deref(), Some("snake"));

        // The other hub spaces count as the Nexus for this: a key popped in the
        // Vault (or the Guild Hall, or the Bazaar) opened the dungeon at the
        // Nexus too, and the game returns the player to the Nexus from it.
        for hub in ["{s.vault}", "{s.guildhall}", "Bazaar"] {
            let mut panel = LiveFeedPanel::new();
            panel.update_location(hub, hub, 0, 0);
            panel.nexus_marker = NexusMarker::InNexus;
            panel.pending_portal_spawn = Some(std::time::Instant::now());
            enter_dungeon(&mut panel, 1, "Snake Pit");
            assert_eq!(
                newest_callout(&panel).as_deref(),
                Some("snake in nexus"),
                "{hub} counts as the nexus"
            );
        }

        // ...and a dungeon whose own MapInfo names one of the Oryx endgame areas
        // as the place it was opened is not a Nexus call either, whatever we
        // walked in from.
        for oryx in ["{s.oryx_s_castle}", "{s.wine_cellar}"] {
            let mut panel = LiveFeedPanel::new();
            panel.update_location(oryx, oryx, 0, 0);
            panel.nexus_marker = NexusMarker::InNexus;
            panel.pending_portal_spawn = Some(std::time::Instant::now());
            panel.update_location("Snake Pit", oryx, 0, 0);
            panel.push_dungeon(1, "Snake Pit", &[], None);
            assert_eq!(newest_callout(&panel).as_deref(), Some("snake"), "{oryx}");
        }

        // A realm entered from the Nexus is not a dungeon call at all, and the
        // Nexus origin must not survive the visit: a dungeon entered from that
        // realm then gets the realm treatment, not `in nex`.
        let mut panel = LiveFeedPanel::new();
        panel.update_location("Nexus", "Nexus", 0, 0);
        panel.nexus_marker = NexusMarker::InNexus;
        panel.update_location("Meridian", "NexusPortal.Meridian", 10, 100);
        panel.pending_portal_spawn = Some(std::time::Instant::now());
        enter_dungeon(&mut panel, 1, "Snake Pit");
        assert_eq!(newest_callout(&panel).as_deref(), Some("snake"));

        // A dungeon keyed open inside another dungeon reports that instance's
        // area, not the Nexus, so it names neither origin.
        let mut panel = LiveFeedPanel::new();
        panel.update_location("Nexus", "Nexus", 0, 0);
        panel.nexus_marker = NexusMarker::InNexus;
        panel.update_location("Spider Den", "Spider Den", 0, 0);
        panel.pending_portal_spawn = Some(std::time::Instant::now());
        panel.update_location("Snake Pit", "Spider Den", 0, 0);
        panel.push_dungeon(1, "Snake Pit", &[], None);
        assert_eq!(newest_callout(&panel).as_deref(), Some("snake"));

        // The shorter marker option appends just its own text.
        let mut panel = LiveFeedPanel::new();
        panel.update_location("Nexus", "Nexus", 0, 0);
        panel.nexus_marker = NexusMarker::Nex;
        panel.pending_portal_spawn = Some(std::time::Instant::now());
        enter_dungeon(&mut panel, 1, "Snake Pit");
        assert_eq!(newest_callout(&panel).as_deref(), Some("snake nex"));
    }

    #[test]
    fn opened_in_nexus_follows_the_joined_instance_not_the_origin() {
        let _assets = crate::test_support::modifier_assets();
        // A party call can arrive from anywhere -- a realm, a dungeon, a closed
        // realm, the castle, the vault. What decides is what we join: an instance
        // whose own MapInfo was opened in a hub reports the plain Nexus as its
        // area (a key popped in the Bazaar and called into party looks like this).
        let origins: [(&str, &str, i32, i32); 4] = [
            ("Sprite World", "NexusPortal.Hearth", 0, 0), // inside a dungeon
            ("Realm of the Mad God", "NexusPortal.Hearth", 20, 100), // in a realm
            ("{s.oryx_s_castle}", "{s.oryx_s_castle}", 0, 0), // Oryx's castle
            ("{s.vault}", "{s.vault}", 0, 0),             // the vault
        ];
        for (map, field, score, max) in origins {
            let mut panel = LiveFeedPanel::new();
            panel.update_location(map, field, score, max);
            panel.nexus_marker = NexusMarker::Nex;
            panel.update_location("Snake Pit", "Nexus", 0, 0);
            panel.push_dungeon(1, "Snake Pit", &[], None);
            assert_eq!(
                newest_callout(&panel).as_deref(),
                Some("snake nex"),
                "joined from {map}"
            );
        }

        // The mirror: whatever we came from, an instance that reports a realm (or
        // any other non-hub area) as its own is not a Nexus call.
        for field in [
            "NexusPortal.Hearth",
            "Hearth",
            "{s.oryx_s_castle}",
            "Spider Den",
        ] {
            let mut panel = LiveFeedPanel::new();
            panel.update_location("Sprite World", "NexusPortal.Hearth", 0, 0);
            panel.nexus_marker = NexusMarker::Nex;
            panel.update_location("Snake Pit", field, 0, 0);
            panel.push_dungeon(1, "Snake Pit", &[], None);
            assert_eq!(newest_callout(&panel).as_deref(), Some("snake"), "{field}");
        }
    }

    #[test]
    fn opened_in_nexus_recompute_follows_the_setting() {
        let _assets = crate::test_support::modifier_assets();
        let mut panel = LiveFeedPanel::new();
        panel.update_location("Nexus", "Nexus", 0, 0);
        panel.pending_portal_spawn = Some(std::time::Instant::now());
        enter_dungeon(&mut panel, 1, "Snake Pit");
        assert_eq!(newest_callout(&panel).as_deref(), Some("snake"));

        // Turning the setting on rewrites the entries already in the feed.
        panel.nexus_marker = NexusMarker::InNexus;
        panel.recompute_dungeon_callouts();
        assert_eq!(newest_callout(&panel).as_deref(), Some("snake in nexus"));

        panel.nexus_marker = NexusMarker::None;
        panel.recompute_dungeon_callouts();
        assert_eq!(newest_callout(&panel).as_deref(), Some("snake"));
    }

    #[test]
    fn opened_in_nexus_from_a_party_call_the_instance_names_no_realm() {
        // The reported case, straight from the packets: standing in Medusa, a
        // friend pops a key in the Nexus and calls it, and the party call lands us
        // in an instance whose own MapInfo names no realm (a hub is not a realm,
        // so the game has nothing to report). The entry never loads a hub map, so
        // this realm-less instance is the origin signal.
        let _assets = crate::test_support::modifier_assets();
        let mut panel = panel_in_realm("Medusa", 20, 100);
        panel.nexus_marker = NexusMarker::Nex;
        // No portal of ours, no host we could name: only the map itself.
        panel.update_location("Lair of Shaitan", "", 0, 0);
        panel.currently_in_dungeon = true;
        panel.push_dungeon(1, "Lair of Shaitan", &[], None);
        assert_eq!(newest_callout(&panel).as_deref(), Some("shait nex"));

        // A dungeon that names the realm we came from was opened in that realm,
        // and stays unmarked.
        let mut panel = panel_in_realm("Medusa", 20, 100);
        panel.nexus_marker = NexusMarker::Nex;
        panel.update_location("Lair of Shaitan", "NexusPortal.Medusa", 0, 0);
        panel.currently_in_dungeon = true;
        panel.push_dungeon(1, "Lair of Shaitan", &[], None);
        assert_eq!(newest_callout(&panel).as_deref(), Some("shait"));

        // So does one that names a different realm (we joined a stranger's realm
        // instance): it belongs to that realm, not the Nexus.
        let mut panel = panel_in_realm("Medusa", 20, 100);
        panel.nexus_marker = NexusMarker::Nex;
        panel.update_location("Lair of Shaitan", "NexusPortal.Zephyr", 0, 0);
        panel.currently_in_dungeon = true;
        panel.push_dungeon(1, "Lair of Shaitan", &[], None);
        assert_eq!(newest_callout(&panel).as_deref(), Some("shait"));

        // The signal is spent with the entry: a second dungeon entered from a
        // realm keeps its own origin (here it names its realm).
        let mut panel = panel_in_realm("Medusa", 20, 100);
        panel.nexus_marker = NexusMarker::Nex;
        panel.update_location("Lair of Shaitan", "", 0, 0);
        panel.currently_in_dungeon = true;
        panel.push_dungeon(1, "Lair of Shaitan", &[], None);
        panel.update_location("Lair of Shaitan", "NexusPortal.Medusa", 0, 0);
        panel.push_dungeon(2, "Lair of Shaitan", &[], None);
        assert_eq!(newest_callout(&panel).as_deref(), Some("shait"));
    }

    #[test]
    fn opened_in_nexus_from_a_party_call_names_the_host_that_arrived_first() {
        // The reported case: standing in a realm, a friend pops a key in the
        // Nexus and calls it, and the party call teleports us straight into that
        // instance. The client connects to the instance's host *before* its
        // MapInfo arrives, so the host is named first -- the hint has to survive
        // until the entry it belongs to shows up.
        let _assets = crate::test_support::modifier_assets();
        let mut panel = panel_in_realm("Zephyr", 20, 100);
        panel.nexus_marker = NexusMarker::InNexus;
        // The hub host is named as the client reconnects...
        panel.set_server_name("USMidWest".to_string());
        // ...and the instance's MapInfo follows it.
        panel.update_location("Davy Jones' Locker", "NexusPortal.Zephyr", 0, 0);
        panel.currently_in_dungeon = true;
        panel.push_dungeon(1, "Snake Pit", &[], None);
        assert_eq!(newest_callout(&panel).as_deref(), Some("snake in nexus"));

        // The hint is spent: the next dungeon entered from a realm keeps its own
        // origin, and a hint that was used up by reaching the Nexus cannot leak
        // into it either.
        let mut panel = panel_in_realm("Zephyr", 20, 100);
        panel.nexus_marker = NexusMarker::InNexus;
        panel.set_server_name("USMidWest".to_string());
        panel.update_location("Nexus", "Nexus", 0, 0);
        panel.update_location("Realm of the Mad God", "NexusPortal.Zephyr", 0, 0);
        panel.update_location("Davy Jones' Locker", "NexusPortal.Zephyr", 0, 0);
        panel.currently_in_dungeon = true;
        panel.push_dungeon(1, "Snake Pit", &[], None);
        assert_eq!(newest_callout(&panel).as_deref(), Some("snake"));
    }

    #[test]
    fn opened_in_nexus_from_a_party_call_is_named_once_its_host_is_known() {
        let _assets = crate::test_support::modifier_assets();
        // The reported case: standing in a realm, a friend pops a key in the
        // Nexus and calls it, and the party call teleports us straight into that
        // instance. No Nexus map is ever loaded, so the only hint is the host we
        // end up on: the hub is the one host RH can name, realm and dungeon
        // backends are unmapped.
        let mut panel = panel_in_realm("Zephyr", 20, 100);
        panel.nexus_marker = NexusMarker::InNexus;
        // The dungeon's MapInfo follows the realm's directly (no portal of ours).
        panel.update_location("Davy Jones' Locker", "NexusPortal.Zephyr", 0, 0);
        panel.currently_in_dungeon = true;
        panel.push_dungeon(1, "Snake Pit", &[], None);
        assert_eq!(
            newest_callout(&panel).as_deref(),
            Some("snake"),
            "the host is only learned a beat later"
        );

        // The instance turns out to live on the USMidWest hub (18.221.120.59).
        panel.set_server_name("USMidWest".to_string());
        assert_eq!(newest_callout(&panel).as_deref(), Some("snake in nexus"));

        // Off by default: the same sequence names nothing.
        let mut panel = panel_in_realm("Zephyr", 20, 100);
        panel.update_location("Davy Jones' Locker", "NexusPortal.Zephyr", 0, 0);
        panel.currently_in_dungeon = true;
        panel.push_dungeon(1, "Snake Pit", &[], None);
        panel.set_server_name("USMidWest".to_string());
        assert_eq!(newest_callout(&panel).as_deref(), Some("snake"));

        // A named host that arrives outside a dungeon (the Nexus itself, or a
        // later reconnect) never rewrites an entry.
        let mut panel = panel_in_realm("Zephyr", 20, 100);
        panel.nexus_marker = NexusMarker::InNexus;
        panel.update_location("Sprite World", "NexusPortal.Zephyr", 0, 0);
        panel.currently_in_dungeon = true;
        panel.push_dungeon(1, "Snake Pit", &[], None);
        panel.currently_in_dungeon = false;
        panel.set_server_name("USMidWest".to_string());
        assert_eq!(newest_callout(&panel).as_deref(), Some("snake"));

        // A dungeon keyed open inside another dungeon runs on that instance's
        // host, which for a hub-opened parent is the hub: the host hint must not
        // call the child a Nexus entry.
        let mut panel = panel_in_realm("Zephyr", 20, 100);
        panel.nexus_marker = NexusMarker::InNexus;
        panel.update_location("Sprite World", "NexusPortal.Zephyr", 0, 0);
        panel.left_from_dungeon = true;
        panel.currently_in_dungeon = true;
        panel.push_dungeon(1, "Snake Pit", &[], None);
        panel.set_server_name("USMidWest".to_string());
        assert_eq!(newest_callout(&panel).as_deref(), Some("snake"));
    }

    #[test]
    fn learned_event_mods_need_repeated_instances_it_stood_alone_in() {
        let _assets = crate::test_support::modifier_assets();
        let mut panel = LiveFeedPanel::new();
        // Only the option's own effect is observable, so turn it off. None of
        // these mods are in the curated list: this is the learned path.
        panel.call_event_mods = false;

        // First two entries: not enough evidence yet, so the tag is called.
        panel.push_dungeon(1, "Snake Pit", &["GENEROUS".to_string()], None);
        panel.push_dungeon(2, "Snake Pit", &["GENEROUS".to_string()], None);
        assert_eq!(newest_callout(&panel).as_deref(), Some("snake generous"));

        // Third entry: the pattern is now recognizable, so the call drops it.
        panel.push_dungeon(3, "Snake Pit", &["GENEROUS".to_string()], None);
        assert_eq!(newest_callout(&panel).as_deref(), Some("snake"));
        assert_eq!(panel.learned_event_mods("Snake Pit"), ["GENEROUS"]);

        // Other dungeons are unaffected (nothing learned for them yet).
        panel.push_dungeon(4, "Spider Den", &["GENEROUS".to_string()], None);
        assert_eq!(newest_callout(&panel).as_deref(), Some("sden generous"));

        // A rolled mod alongside the event mod is still called.
        panel.push_dungeon(
            5,
            "Snake Pit",
            &["GENEROUS".to_string(), "KEYFAIRY".to_string()],
            None,
        );
        assert_eq!(newest_callout(&panel).as_deref(), Some("snake keyf"));
    }

    #[test]
    fn repeated_map_info_packets_do_not_teach_event_mods() {
        let _assets = crate::test_support::modifier_assets();
        let mut panel = LiveFeedPanel::new();
        panel.call_event_mods = false;

        // The client re-sends MapInfo for the same instance. Those are duplicates
        // of one run, not evidence that the mod is applied to every instance this
        // week, so they must not count towards the learning threshold.
        for _ in 0..4 {
            panel.push_dungeon(1, "Snake Pit", &["GENEROUS".to_string()], None);
        }
        assert!(panel.learned_event_mods("Snake Pit").is_empty());
        assert_eq!(newest_callout(&panel).as_deref(), Some("snake generous"));

        // Real instances still count: two more runs (new seeds) teach it.
        panel.push_dungeon(2, "Snake Pit", &["GENEROUS".to_string()], None);
        panel.push_dungeon(3, "Snake Pit", &["GENEROUS".to_string()], None);
        assert_eq!(panel.learned_event_mods("Snake Pit"), ["GENEROUS"]);
        assert_eq!(newest_callout(&panel).as_deref(), Some("snake"));
    }

    #[test]
    fn learned_event_mods_honor_the_configured_run_count() {
        let _assets = crate::test_support::modifier_assets();
        let mut panel = LiveFeedPanel::new();
        panel.call_event_mods = false;
        // Ask for four runs instead of the default three: three aren't enough.
        panel.learn_event_mods_runs = 4;
        for seed in [1, 2, 3] {
            panel.push_dungeon(seed, "Snake Pit", &["GENEROUS".to_string()], None);
        }
        assert!(panel.learned_event_mods("Snake Pit").is_empty());
        assert_eq!(newest_callout(&panel).as_deref(), Some("snake generous"));
        panel.push_dungeon(4, "Snake Pit", &["GENEROUS".to_string()], None);
        assert_eq!(panel.learned_event_mods("Snake Pit"), ["GENEROUS"]);
        assert_eq!(newest_callout(&panel).as_deref(), Some("snake"));
    }

    #[test]
    fn learned_event_mods_can_be_switched_off() {
        let _assets = crate::test_support::modifier_assets();
        let mut panel = LiveFeedPanel::new();
        panel.call_event_mods = false;
        panel.learn_event_mods = false;
        for seed in [1, 2, 3, 4] {
            panel.push_dungeon(seed, "Snake Pit", &["GENEROUS".to_string()], None);
        }
        assert!(panel.learned_event_mods("Snake Pit").is_empty());
        assert_eq!(newest_callout(&panel).as_deref(), Some("snake generous"));
    }

    #[test]
    fn learned_event_mods_skip_the_first_natural_instance_then_clear() {
        let _assets = crate::test_support::modifier_assets();
        let mut panel = LiveFeedPanel::new();
        panel.call_event_mods = false;

        for seed in [1, 2, 3] {
            panel.push_dungeon(seed, "Snake Pit", &["GENEROUS".to_string()], None);
        }
        assert_eq!(panel.learned_event_mods("Snake Pit"), ["GENEROUS"]);

        // The event ends: the natural occurrence alongside a seasonal mod still
        // omits the learned tag for this run.
        panel.push_dungeon(
            4,
            "Snake Pit",
            &["GENEROUS".to_string(), "KEYFAIRY".to_string()],
            None,
        );
        assert_eq!(panel.learned_event_mods("Snake Pit"), ["GENEROUS"]);
        assert_eq!(newest_callout(&panel).as_deref(), Some("snake keyf"));

        // The next natural instance without the event mod resolves the tag.
        panel.push_dungeon(5, "Snake Pit", &["KEYFAIRY".to_string()], None);
        assert!(panel.learned_event_mods("Snake Pit").is_empty());
        assert_eq!(newest_callout(&panel).as_deref(), Some("snake keyf"));

        // A later event-mod run is called normally while relearning.
        panel.push_dungeon(6, "Snake Pit", &["GENEROUS".to_string()], None);
        assert!(panel.learned_event_mods("Snake Pit").is_empty());
        assert_eq!(newest_callout(&panel).as_deref(), Some("snake generous"));
    }

    #[test]
    fn learned_event_mods_recompute_when_run_count_changes() {
        let _assets = crate::test_support::modifier_assets();
        let mut settings = realmhound_core::settings::LiveFeedSettings {
            call_event_mods: false,
            learn_event_mods: true,
            learn_event_mods_runs: 3,
            ..Default::default()
        };
        let mut panel = LiveFeedPanel::new();
        panel.apply_live_feed_settings(&settings);
        for seed in [1, 2, 3] {
            panel.push_dungeon(seed, "Snake Pit", &["GENEROUS".to_string()], None);
        }
        assert_eq!(panel.learned_event_mods("Snake Pit"), ["GENEROUS"]);
        assert_eq!(newest_callout(&panel).as_deref(), Some("snake"));

        // Raising the run requirement above the three observed runs immediately
        // returns the mod to existing callouts.
        settings.learn_event_mods_runs = 4;
        panel.apply_live_feed_settings(&settings);
        assert!(panel.learned_event_mods("Snake Pit").is_empty());
        assert_eq!(newest_callout(&panel).as_deref(), Some("snake generous"));

        // Lowering it back re-identifies the mod from the same history.
        settings.learn_event_mods_runs = 2;
        panel.apply_live_feed_settings(&settings);
        assert_eq!(panel.learned_event_mods("Snake Pit"), ["GENEROUS"]);
        assert_eq!(newest_callout(&panel).as_deref(), Some("snake"));
    }

    #[test]
    fn learned_event_mods_expire_two_weeks_after_removal() {
        let _assets = crate::test_support::modifier_assets();
        let mut panel = LiveFeedPanel::new();
        panel.call_event_mods = false;
        let start = std::time::Instant::now();
        panel.event_instant = Some(start);
        for seed in [1, 2, 3] {
            panel.push_dungeon(seed, "Snake Pit", &["GENEROUS".to_string()], None);
        }
        assert_eq!(panel.learned_event_mods("Snake Pit"), ["GENEROUS"]);

        // No new dungeon data arrives for two weeks: the tag expires and the
        // callout gets the mod back.
        let later = start + EVENT_MOD_TAG_MAX_AGE + std::time::Duration::from_secs(1);
        panel.event_instant = Some(later);
        assert!(panel.learned_event_mods("Snake Pit").is_empty());
        panel.recompute_dungeon_callouts();
        assert_eq!(newest_callout(&panel).as_deref(), Some("snake generous"));

        // A run after expiry is called normally instead of re-learning from the
        // stale event history.
        panel.push_dungeon(4, "Snake Pit", &["GENEROUS".to_string()], None);
        assert!(panel.learned_event_mods("Snake Pit").is_empty());
        assert_eq!(newest_callout(&panel).as_deref(), Some("snake generous"));
    }

    #[test]
    fn learned_event_mods_need_equal_tokens_across_runs() {
        let _assets = crate::test_support::modifier_assets();
        let mut panel = LiveFeedPanel::new();
        panel.call_event_mods = false;
        // Three runs where no single mod appears in all of them, so nothing is
        // learned and every tag is still called. (None of these mods is in the
        // curated event list, so only the learning path can drop one.)
        panel.push_dungeon(
            1,
            "Snake Pit",
            &["GENEROUS".to_string(), "KEYFAIRY".to_string()],
            None,
        );
        panel.push_dungeon(
            2,
            "Snake Pit",
            &["KEYFAIRY".to_string(), "NILDROPS".to_string()],
            None,
        );
        panel.push_dungeon(
            3,
            "Snake Pit",
            &["GENEROUS".to_string(), "NILDROPS".to_string()],
            None,
        );
        assert!(panel.learned_event_mods("Snake Pit").is_empty());
        // Tags keep their reward-mod list order (Nildrops precedes Generous).
        assert_eq!(
            newest_callout(&panel).as_deref(),
            Some("snake nildrop generous")
        );
    }

    #[test]
    fn realm_status_skips_party_joins_and_key_pops() {
        let _assets = crate::test_support::modifier_assets();
        let mut panel = panel_in_realm("Medusa", 95, 100);
        panel.realm_status = realmhound_core::settings::RealmStatusMode::Closing;
        // No observed portal spawn -> a party-call join, which has no realm of
        // its own to name.
        panel.update_location("Spider Den", "NexusPortal.Medusa", 0, 0);
        panel.push_dungeon(1, "Spider Den", &[], None);
        assert_eq!(newest_callout(&panel).as_deref(), Some("sden"));

        // A key popped in a hub (no realm score) names nothing either.
        let mut panel = LiveFeedPanel::new();
        panel.realm_status = realmhound_core::settings::RealmStatusMode::Closing;
        panel.pending_portal_spawn = Some(std::time::Instant::now());
        panel.update_location("Spider Den", "NexusPortal.Medusa", 0, 0);
        panel.push_dungeon(1, "Spider Den", &[], None);
        assert_eq!(newest_callout(&panel).as_deref(), Some("sden"));
    }

    #[test]
    fn realm_status_is_not_named_for_dungeons_opened_outside_a_realm() {
        let _assets = crate::test_support::modifier_assets();
        let mut panel = panel_in_realm("Medusa", 74, 100);
        panel.realm_status = realmhound_core::settings::RealmStatusMode::Score;
        panel.realm_status_threshold = 50;

        // Realm -> Oryx's Castle: the realm score is only remembered from here on
        // (the castle is not a realm), so a dungeon keyed open inside it names
        // nothing even though the score is still known.
        panel.update_location("Oryx's Castle", "NexusPortal.Medusa", 0, 0);
        assert_eq!(
            panel.get_score_percent(),
            Some(74),
            "the castle keeps the remembered score"
        );
        panel.pending_portal_spawn = Some(std::time::Instant::now());
        enter_dungeon(&mut panel, 1, "The Nest");
        assert_eq!(newest_callout(&panel).as_deref(), Some("nest"));

        // Same for the rest of the Oryx endgame sequence.
        for area in ["Oryx's Chamber", "Wine Cellar", "Oryx's Sanctuary"] {
            let mut panel = panel_in_realm("Medusa", 74, 100);
            panel.realm_status = realmhound_core::settings::RealmStatusMode::Score;
            panel.realm_status_threshold = 50;
            panel.update_location(area, "NexusPortal.Medusa", 0, 0);
            panel.pending_portal_spawn = Some(std::time::Instant::now());
            enter_dungeon(&mut panel, 1, "The Nest");
            assert_eq!(
                newest_callout(&panel).as_deref(),
                Some("nest"),
                "{area} is not a realm entry"
            );
        }

        // A dungeon entered from another dungeon (a key popped inside it) names
        // nothing either, while the realm entry itself still does.
        let mut panel = panel_in_realm("Medusa", 74, 100);
        panel.realm_status = realmhound_core::settings::RealmStatusMode::Score;
        panel.realm_status_threshold = 50;
        panel.pending_portal_spawn = Some(std::time::Instant::now());
        enter_dungeon(&mut panel, 1, "Snake Pit");
        assert_eq!(
            newest_callout(&panel).as_deref(),
            Some("snake in 74% realm")
        );
        panel.pending_portal_spawn = Some(std::time::Instant::now());
        enter_dungeon(&mut panel, 2, "The Nest");
        assert_eq!(newest_callout(&panel).as_deref(), Some("nest"));

        // The Nexus clears the realm score outright, so a key popped there has
        // nothing to name.
        let mut panel = panel_in_realm("Medusa", 74, 100);
        panel.realm_status = realmhound_core::settings::RealmStatusMode::Score;
        panel.realm_status_threshold = 50;
        panel.update_location("Nexus", "Nexus", -1, -1);
        panel.pending_portal_spawn = Some(std::time::Instant::now());
        enter_dungeon(&mut panel, 1, "The Nest");
        assert_eq!(newest_callout(&panel).as_deref(), Some("nest"));
    }

    #[test]
    fn realm_status_drops_when_the_realm_is_left() {
        let _assets = crate::test_support::modifier_assets();
        let mut panel = panel_in_realm("Medusa", 74, 100);
        panel.realm_status = realmhound_core::settings::RealmStatusMode::Score;
        panel.realm_status_threshold = 50;
        panel.pending_portal_spawn = Some(std::time::Instant::now());
        enter_dungeon(&mut panel, 1, "Snake Pit");
        assert_eq!(
            newest_callout(&panel).as_deref(),
            Some("snake in 74% realm")
        );

        // Leaving for another realm invalidates the captured score: a settings
        // change must not re-append it to the old row.
        panel.update_location("Realm of the Mad God", "NexusPortal.Hydra", 10, 100);
        panel.recompute_dungeon_callouts();
        assert_eq!(newest_callout(&panel).as_deref(), Some("snake"));

        // Same realm (e.g. re-entering the dungeon) keeps it.
        let mut panel = panel_in_realm("Medusa", 74, 100);
        panel.realm_status = realmhound_core::settings::RealmStatusMode::Score;
        panel.realm_status_threshold = 50;
        panel.pending_portal_spawn = Some(std::time::Instant::now());
        enter_dungeon(&mut panel, 1, "Snake Pit");
        panel.recompute_dungeon_callouts();
        assert_eq!(
            newest_callout(&panel).as_deref(),
            Some("snake in 74% realm")
        );
    }

    #[test]
    fn push_dungeon_anchors_countdown_to_portal_spawn() {
        let mut panel = LiveFeedPanel::new();
        panel.pending_portal_spawn =
            Some(std::time::Instant::now() - std::time::Duration::from_secs(25));
        panel.push_dungeon(1, "Spider Den", &["CHEF".to_string()], None);
        let now = std::time::Instant::now();
        match panel.entries.front().unwrap() {
            FeedEntry::Dungeon(d) => {
                let rem = d.remaining(now);
                assert!(!d.estimated);
                assert!(rem <= std::time::Duration::from_secs(5));
                assert!(rem > std::time::Duration::from_secs(3));
            }
            other => panic!("Expected Dungeon entry, got {:?}", other),
        }
        // The spawn anchor is consumed by the push.
        assert!(panel.pending_portal_spawn.is_none());
    }

    #[test]
    fn push_dungeon_ignores_stale_portal_anchor() {
        let mut panel = LiveFeedPanel::new();
        // A spawn older than the 30s join window can't be the portal we entered.
        panel.pending_portal_spawn =
            Some(std::time::Instant::now() - std::time::Duration::from_secs(40));
        panel.push_dungeon(1, "Spider Den", &["CHEF".to_string()], None);
        let now = std::time::Instant::now();
        match panel.entries.front().unwrap() {
            FeedEntry::Dungeon(d) => {
                // Falls back to entry time: an estimated, near-full 25s window.
                assert!(d.estimated);
                let rem = d.remaining(now);
                assert!(rem > std::time::Duration::from_secs(23));
                assert!(rem <= std::time::Duration::from_secs(25));
            }
            other => panic!("Expected Dungeon entry, got {:?}", other),
        }
    }

    #[test]
    fn different_fp_produces_new_entry_for_same_dungeon() {
        // Entering a new instance of the same dungeon (different fp/
        // map seed) must produce a fresh feed entry even without visiting a hub.
        let mut panel = LiveFeedPanel::new();
        panel.push_dungeon(100, "Spider Den", &[], None);
        panel.push_dungeon(200, "Spider Den", &[], None);
        assert_eq!(dungeon_count(&panel), 2);
    }

    #[test]
    fn push_dungeon_normalizes_localization_keys() {
        let mut panel = LiveFeedPanel::new();
        panel.push_dungeon(1, "{s.wine_cellar}", &[], None);
        match panel.entries.front().unwrap() {
            FeedEntry::Dungeon(d) => assert_eq!(d.dungeon_name, "Wine Cellar"),
            other => panic!("Expected Dungeon entry, got {:?}", other),
        }
    }

    #[test]
    fn push_dungeon_stores_callout_for_known_dungeon() {
        let _assets = crate::test_support::modifier_assets();
        let mut panel = LiveFeedPanel::new();
        // Snake Pit -> "snake"; Looting (+50 loot) -> "50 lb" (percent off by default).
        panel.push_dungeon(1, "Snake Pit", &["LOOTING".to_string()], None);
        match panel.entries.front().unwrap() {
            FeedEntry::Dungeon(d) => {
                assert_eq!(d.callout.as_deref(), Some("snake 50 lb"));
                assert!(!d.is_dimitus);
            }
            other => panic!("Expected Dungeon entry, got {:?}", other),
        }
    }

    #[test]
    fn push_dungeon_dimitus_suppressed_by_default_and_can_be_enabled() {
        // Default: Dimitus reward-mod entry is disabled, so a Dimitus dungeon
        // produces no callout (but is still flagged).
        let mut panel = LiveFeedPanel::new();
        panel.push_dungeon(1, "Snake Pit", &["DIMITUS".to_string()], None);
        match panel.entries.front().unwrap() {
            FeedEntry::Dungeon(d) => {
                assert_eq!(d.callout, None);
                assert!(d.is_dimitus);
            }
            other => panic!("Expected Dungeon entry, got {:?}", other),
        }

        // When the Dimitus entry is enabled, the dungeon gets a callout with a
        // trailing `dimitus` tag.
        let mut mods = realmhound_core::settings::default_reward_mods();
        if let Some(entry) = mods.iter_mut().find(|e| e.id == "DIMITUS") {
            entry.enabled = true;
        }
        let mut panel = LiveFeedPanel::new();
        panel.apply_live_feed_settings(&realmhound_core::settings::LiveFeedSettings {
            reward_mods: mods,
            ..Default::default()
        });
        panel.push_dungeon(1, "Snake Pit", &["DIMITUS".to_string()], None);
        match panel.entries.front().unwrap() {
            FeedEntry::Dungeon(d) => {
                let callout = d.callout.as_deref().expect("enabled dimitus has callout");
                assert!(callout.starts_with("snake "), "{callout}");
                assert!(callout.ends_with(" dimitus"), "{callout}");
                assert!(d.is_dimitus);
            }
            other => panic!("Expected Dungeon entry, got {:?}", other),
        }
    }

    #[test]
    fn push_dungeon_unknown_nickname_falls_back_to_full_name() {
        let _assets = crate::test_support::modifier_assets();
        let mut panel = LiveFeedPanel::new();
        panel.push_dungeon(1, "Some Unknown Place", &["LOOTING".to_string()], None);
        match panel.entries.front().unwrap() {
            FeedEntry::Dungeon(d) => {
                assert_eq!(d.callout.as_deref(), Some("some unknown place 50 lb"))
            }
            other => panic!("Expected Dungeon entry, got {:?}", other),
        }
    }

    #[test]
    fn push_dungeon_non_callable_stays_in_feed_without_callout() {
        // The Void is non-callable: it appears in the feed but has no callout,
        // even with the Dimitus modifier present.
        let mut panel = LiveFeedPanel::new();
        panel.push_dungeon(1, "The Void", &["DIMITUS".to_string()], None);
        match panel.entries.front().unwrap() {
            FeedEntry::Dungeon(d) => {
                assert_eq!(d.dungeon_name, "The Void");
                assert_eq!(d.callout, None);
                assert!(d.is_dimitus);
                // Non-callable dungeons start expired (no join timer).
                assert!(d.remaining(std::time::Instant::now()).is_zero());
            }
            other => panic!("Expected Dungeon entry, got {:?}", other),
        }
    }

    #[test]
    fn settings_change_recomputes_existing_callouts() {
        let _assets = crate::test_support::modifier_assets();
        use realmhound_core::settings::LiveFeedSettings;
        let mut panel = LiveFeedPanel::new();
        panel.push_dungeon(1, "Snake Pit", &["LOOTING".to_string()], None);

        // Initially: percent sign is omitted (default off).
        match panel.entries.front().unwrap() {
            FeedEntry::Dungeon(d) => assert_eq!(d.callout.as_deref(), Some("snake 50 lb")),
            other => panic!("Expected Dungeon entry, got {:?}", other),
        }

        // Toggle percent sign on -> existing entry updates retroactively.
        panel.apply_live_feed_settings(&LiveFeedSettings {
            callout_percent: true,
            ..Default::default()
        });
        match panel.entries.front().unwrap() {
            FeedEntry::Dungeon(d) => assert_eq!(d.callout.as_deref(), Some("snake 50% lb")),
            other => panic!("Expected Dungeon entry, got {:?}", other),
        }

        // Toggle back off -> percent disappears.
        panel.apply_live_feed_settings(&LiveFeedSettings {
            callout_percent: false,
            ..Default::default()
        });
        match panel.entries.front().unwrap() {
            FeedEntry::Dungeon(d) => assert_eq!(d.callout.as_deref(), Some("snake 50 lb")),
            other => panic!("Expected Dungeon entry, got {:?}", other),
        }
    }

    #[test]
    fn push_dungeon_resolves_nickname_from_localization_key() {
        // Unresolved localization keys are title-cased by format_dungeon_name,
        // so "The..." nicknames still match.
        let mut panel = LiveFeedPanel::new();
        panel.push_dungeon(1, "{s.the_third_dimension}", &[], None);
        match panel.entries.front().unwrap() {
            FeedEntry::Dungeon(d) => {
                assert_eq!(d.dungeon_name, "The Third Dimension");
                assert_eq!(d.callout.as_deref(), Some("3D"));
            }
            other => panic!("Expected Dungeon entry, got {:?}", other),
        }
    }

    // === DM Entry Tests ===

    #[test]
    fn push_dm_creates_direct_message_entry() {
        let mut panel = LiveFeedPanel::new();
        panel.push_dm("Player1".into(), "Hello!".into());
        assert_eq!(panel.entries.len(), 1);
        match panel.entries.front().unwrap() {
            FeedEntry::DirectMessage(dm) => {
                assert_eq!(dm.sender, "Player1");
                assert_eq!(dm.text, "Hello!");
            }
            other => panic!("Expected DirectMessage entry, got {:?}", other),
        }
    }

    #[test]
    fn dm_entry_hidden_by_filter() {
        let mut panel = LiveFeedPanel::new();
        panel.push_dm("Player1".into(), "test".into());
        assert!(panel.entry_passes_filter(panel.entries.front().unwrap()));

        // Filter bar toggle hides DMs
        panel.show_dms_filter = false;
        assert!(!panel.entry_passes_filter(panel.entries.front().unwrap()));

        // Global setting also hides DMs
        panel.show_dms_filter = true;
        panel.show_dms = false;
        assert!(!panel.entry_passes_filter(panel.entries.front().unwrap()));
    }

    #[test]
    fn dm_display_enabled_mirrors_setting() {
        let mut panel = LiveFeedPanel::new();
        assert!(panel.dm_display_enabled());

        panel.show_dms = false;
        assert!(!panel.dm_display_enabled());
    }

    // === /who Roster Tests ===

    #[test]
    fn parse_who_roster_sorts_case_insensitively() {
        let names = parse_who_roster("Players online (3): charlie, Alice, bob").unwrap();
        assert_eq!(names, vec!["Alice", "bob", "charlie"]);
    }

    #[test]
    fn parse_who_roster_single_player() {
        let names = parse_who_roster("Players online (1): Solo").unwrap();
        assert_eq!(names, vec!["Solo"]);
    }

    #[test]
    fn parse_who_roster_empty_roster() {
        let names = parse_who_roster("Players online (0): ").unwrap();
        assert!(names.is_empty());
    }

    #[test]
    fn parse_who_roster_ignores_non_who_text() {
        assert!(parse_who_roster("Hello there").is_none());
        assert!(parse_who_roster("Player has left the party").is_none());
    }

    #[test]
    fn parse_who_roster_tolerates_extra_whitespace_and_dupes() {
        let names = parse_who_roster("Players online (4):  bob ,,alice, bob ,").unwrap();
        assert_eq!(names, vec!["alice", "bob"]);
    }

    #[test]
    fn push_who_roster_creates_entry_and_respects_toggle() {
        let mut panel = LiveFeedPanel::new();
        panel.push_who_roster(vec!["a".into(), "b".into()]);
        assert_eq!(panel.entries.len(), 1);
        let entry = panel.entries.front().unwrap();
        match entry {
            FeedEntry::WhoRoster(r) => assert_eq!(r.names.len(), 2),
            other => panic!("Expected WhoRoster entry, got {:?}", other),
        }
        assert!(panel.entry_passes_filter(entry));

        panel.show_who_roster = false;
        assert!(!panel.entry_passes_filter(panel.entries.front().unwrap()));
    }

    // === /server Command Tests ===

    #[test]
    fn parse_server_command_realm() {
        let (server, realm) = parse_server_command("EUWest NexusPortal.Meridian").unwrap();
        assert_eq!(server, "EUWest");
        assert_eq!(realm.as_deref(), Some("Meridian"));
    }

    #[test]
    fn parse_server_command_plain_realm_format() {
        let (server, realm) = parse_server_command("USNorthWest Reverie").unwrap();
        assert_eq!(server, "USNorthWest");
        assert_eq!(realm.as_deref(), Some("Reverie"));
        let (server, realm) = parse_server_command("EUWest Meridian").unwrap();
        assert_eq!(server, "EUWest");
        assert_eq!(realm.as_deref(), Some("Meridian"));
    }

    #[test]
    fn parse_server_command_localized_json_location() {
        let (server, realm) =
            parse_server_command(r#"EUWest {"k":"NexusPortal.Horizon"}"#).unwrap();
        assert_eq!(server, "EUWest");
        assert_eq!(realm.as_deref(), Some("Horizon"));

        let (server, realm) = parse_server_command(r#"EUWest {"k":"Nexus"}"#).unwrap();
        assert_eq!(server, "EUWest");
        assert_eq!(realm, None);
    }

    #[test]
    fn parse_server_command_nexus_has_no_realm() {
        let (server, realm) = parse_server_command("EUWest Nexus").unwrap();
        assert_eq!(server, "EUWest");
        assert_eq!(realm, None);
    }

    #[test]
    fn parse_server_command_tolerates_surrounding_whitespace() {
        let (server, realm) = parse_server_command("  USMidWest2 NexusPortal.Djinn  ").unwrap();
        assert_eq!(server, "USMidWest2");
        assert_eq!(realm.as_deref(), Some("Djinn"));
    }

    #[test]
    fn parse_server_command_ignores_ordinary_chat() {
        assert!(parse_server_command("EUWest is popping right now").is_none());
        assert!(parse_server_command("come to NexusPortal.Meridian").is_none());
        assert!(parse_server_command("Hello there").is_none());
        assert!(parse_server_command("EUWest NexusPortal.").is_none());
        assert!(parse_server_command("EU-West Nexus").is_none());
        assert!(parse_server_command("EUWest test").is_none());
        assert!(parse_server_command("UnknownServer Reverie").is_none());
        assert!(parse_server_command("USNorthWest").is_none());
    }

    #[test]
    fn apply_server_command_overrides_header() {
        let mut panel = LiveFeedPanel::new();
        // Entering a realm sets the name.
        panel.apply_server_command("EUWest".into(), Some("Meridian".into()));
        assert_eq!(panel.server_name.as_deref(), Some("EUWest"));
        assert_eq!(panel.realm_name.as_deref(), Some("Meridian"));

        // A hub reply clears realm state but keeps the server.
        panel.apply_server_command("EUWest".into(), None);
        assert_eq!(panel.server_name.as_deref(), Some("EUWest"));
        assert_eq!(panel.realm_name, None);
    }

    #[test]
    fn apply_server_command_different_realm_clears_stale_score() {
        let mut panel = LiveFeedPanel::new();
        panel.realm_name = Some("Medusa".into());
        panel.realm_score = Some((10, 100));
        panel.is_score_stale = true;
        // Same realm keeps the score.
        panel.apply_server_command("EUWest".into(), Some("Medusa".into()));
        assert_eq!(panel.realm_score, Some((10, 100)));
        // A different realm invalidates it.
        panel.apply_server_command("EUWest".into(), Some("Meridian".into()));
        assert_eq!(panel.realm_score, None);
        assert!(!panel.is_score_stale);
    }

    #[test]
    fn apply_server_command_preserves_dungeon_flag() {
        let mut panel = LiveFeedPanel::new();
        panel.realm_name = Some("Lumen".into());
        panel.currently_in_dungeon = true;
        // A `/server` reply while inside a dungeon reports the parent realm and
        // must not clear the dungeon flag (keeps portal icon + Oryx-lag gate).
        panel.apply_server_command("EUWest".into(), Some("Lumen".into()));
        assert!(panel.currently_in_dungeon);
        // A hub reply ("<Server> Nexus") is ambiguous: it also arrives inside a
        // dungeon opened from the Nexus, so it must NOT clear the dungeon flag
        // either. MapChanged clears it on the real exit to the Nexus.
        panel.apply_server_command("EUWest".into(), None);
        assert!(panel.currently_in_dungeon);
        assert!(panel.realm_name.is_none());
    }

    fn text_packet(
        name: &str,
        object_id: i32,
        recipient: &str,
        text: &str,
    ) -> realmhound_core::protocol::TextPacket {
        realmhound_core::protocol::TextPacket {
            name: name.to_string(),
            object_id,
            num_stars: 0,
            bubble_time: 0,
            recipient: recipient.to_string(),
            text: text.to_string(),
            clean_text: text.to_string(),
            is_supporter: false,
            star_background: 0,
        }
    }

    #[test]
    fn server_command_packet_accepts_system_message() {
        // System announcement: negative object id, no recipient.
        let p = text_packet("", -1, "", "EUWest NexusPortal.Meridian");
        let (server, realm) = parse_server_command_packet(&p).unwrap();
        assert_eq!(server, "EUWest");
        assert_eq!(realm.as_deref(), Some("Meridian"));
    }

    #[test]
    fn server_command_packet_accepts_plain_realm_system_message() {
        let p = text_packet("", -1, "", "USNorthWest Reverie");
        let (server, realm) = parse_server_command_packet(&p).unwrap();
        assert_eq!(server, "USNorthWest");
        assert_eq!(realm.as_deref(), Some("Reverie"));
    }

    #[test]
    fn server_command_packet_uses_clean_text_when_display_text_differs() {
        let mut p = text_packet("", -1, "", "");
        p.clean_text = "EUWest Meridian".into();
        let (server, realm) = parse_server_command_packet(&p).unwrap();
        assert_eq!(server, "EUWest");
        assert_eq!(realm.as_deref(), Some("Meridian"));
    }

    #[test]
    fn server_command_packet_accepts_localized_realm_reply() {
        let p = text_packet("", -1, "", r#"EUWest {"k":"NexusPortal.Horizon"}"#);
        let (server, realm) = parse_server_command_packet(&p).unwrap();
        assert_eq!(server, "EUWest");
        assert_eq!(realm.as_deref(), Some("Horizon"));
    }

    #[test]
    fn server_command_packet_rejects_player_chat_spoof() {
        // Public chat from a player (object id >= 0) cannot spoof the header.
        let public = text_packet("Spoofer", 42, "", "EUWest Nexus");
        assert!(parse_server_command_packet(&public).is_none());
        // Whisper/party/guild directed messages carry a recipient.
        let whisper = text_packet("", -1, "Me", "EUWest Nexus");
        assert!(parse_server_command_packet(&whisper).is_none());
    }

    #[test]
    fn recover_live_events_adds_only_new_events() {
        use crate::processing::contract::{LiveEventEntry, LiveEventView, LiveEventWindow};

        let mut panel = LiveFeedPanel::default();
        panel.recover_live_events(&LiveEventWindow {
            events: vec![LiveEventEntry {
                seq: 1,
                at: chrono::Utc::now(),
                event: LiveEventView::BossCall {
                    boss_id: 10,
                    name: "First".to_string(),
                    server_name: None,
                    realm_name: None,
                },
            }],
            dropped_before_seq: 0,
            rev: 1,
        });
        assert_eq!(panel.entries.len(), 1);

        panel.recover_live_events(&LiveEventWindow {
            events: vec![
                LiveEventEntry {
                    seq: 1,
                    at: chrono::Utc::now(),
                    event: LiveEventView::BossCall {
                        boss_id: 10,
                        name: "First".to_string(),
                        server_name: None,
                        realm_name: None,
                    },
                },
                LiveEventEntry {
                    seq: 2,
                    at: chrono::Utc::now(),
                    event: LiveEventView::BossCall {
                        boss_id: 11,
                        name: "Second".to_string(),
                        server_name: None,
                        realm_name: None,
                    },
                },
                LiveEventEntry {
                    seq: 3,
                    at: chrono::Utc::now(),
                    event: LiveEventView::KeyPop {
                        opener: "Popper".to_string(),
                        key_id: 7,
                        dungeon_name: "Dungeon".to_string(),
                        thankable: true,
                    },
                },
                LiveEventEntry {
                    seq: 4,
                    at: chrono::Utc::now(),
                    event: LiveEventView::Dungeon {
                        fp: 1,
                        display_name: "Spider Den".to_string(),
                        modifiers: Vec::new(),
                        grade: None,
                        origin: Default::default(),
                    },
                },
            ],
            dropped_before_seq: 0,
            rev: 2,
        });
        assert_eq!(panel.entries.len(), 4, "seq 1 is not replayed");
    }

    #[test]
    fn unmatched_modifiers_warn_once_per_unique_token_set() {
        let temp = tempfile::tempdir().unwrap();
        let log_path = temp.path().join("live_feed.log");
        let output = std::fs::File::create(&log_path).unwrap();
        let subscriber = tracing_subscriber::fmt()
            .without_time()
            .with_ansi(false)
            .with_max_level(tracing::Level::WARN)
            .with_writer(move || output.try_clone().unwrap())
            .finish();

        tracing::subscriber::with_default(subscriber, || {
            let mut panel = LiveFeedPanel::default();
            let set_a = vec![
                "UNMATCHED_MOD_ONE".to_string(),
                "UNMATCHED_MOD_TWO".to_string(),
            ];
            let set_a_reordered = vec![
                "UNMATCHED_MOD_TWO".to_string(),
                "UNMATCHED_MOD_ONE".to_string(),
            ];
            let set_b = vec!["UNMATCHED_MOD_THREE".to_string()];

            panel.push_dungeon(1, "Snake Pit", &set_a, None);
            panel.push_dungeon(2, "Undead Lair", &set_a, None);
            panel.push_dungeon(3, "Abyss of Demons", &set_a_reordered, None);
            panel.push_dungeon(4, "Spider Den", &set_b, None);
        });

        let logged = std::fs::read_to_string(&log_path).unwrap();
        let warn_lines: Vec<&str> = logged.lines().collect();
        assert_eq!(warn_lines.len(), 2, "got: {logged}");
        assert!(warn_lines[0].contains("WARN") && warn_lines[0].contains("[LIVE_FEED]"));
        assert!(warn_lines[0].contains("UNMATCHED_MOD_ONE"));
        assert!(warn_lines[1].contains("WARN") && warn_lines[1].contains("[LIVE_FEED]"));
        assert!(warn_lines[1].contains("UNMATCHED_MOD_THREE"));
    }
}
