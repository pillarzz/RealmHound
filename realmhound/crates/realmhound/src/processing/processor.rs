//! The `PacketProcessor` owns the full packet-processing model and runs the
//! entire `process_packets` + `dispatch_event` pipeline, emitting derived
//! [`WorkerAction`]s and maintaining a coalesced [`ViewState`] snapshot.
//!
//! Session 1: driven synchronously from the UI's `update()`. Session 2 moves it
//! onto a worker thread; the public surface (`process_available`, `apply_control`,
//! the accessors, and the contract types) is shaped to make that move mechanical.

use std::sync::{Arc, RwLock};

use std::path::PathBuf;

use realmhound_core::{
    capture::{CaptureWriter, RawPacket},
    combat::{CombatManager, LiveFightSnapshot},
    loot::{shiny_bag_tier, LootTracker, RecentBossKill},
    protocol::{ip_to_server_name, parse_packet_with_status, Packet, ParsedPacket},
    session::{AccountVerifyResult, HelloAction},
    stats::{
        exalt_proficiency::mastery_dmg_tenths, extract_account_identity, extract_encounter_spawns,
        extract_inventory_changes, extract_pet_backpack_slots, extract_pet_identity,
        extract_pet_inventory_updates, parse_player_appearance, parse_player_inventory,
        shot_damage_bonus, ShotDamageBonus,
    },
    stream::{parse_tcp_segment, ConnectionKey, TcpReassembler},
    thanks::AreaUnlockKind,
    vault::{
        AccountData, AccountDataRepository, CloseCallSync, LiveVaultData, LiveVaultItem,
        StatAwardSync, VaultType,
    },
    GameEvent, GameSession, PacketRouter, RouteResult, Settings,
};

use super::party_alerts::{party_alerts, PartyAlertTracker};
use super::realm_discovery::RealmDiscovery;
use crate::panels::chat::{ChatMessage, ChatType};
use crate::processing::mission_tracker::{MissionTracker, MissionView};
use crate::sound::SoundType;

use super::contract::{
    AccountOperationScope, AudioCommand, ControlMsg, DbCloseError, EncounterSet, EncounterView,
    FeedContext, FeedContextEntry, FeedContextEvent, LiveEventEntry, LiveEventView,
    LiveEventWindow, LiveLootSnapshot, PartyMemberView, PartyView, QuestView, TokenState,
    ViewState, WorkerAction,
};
use realmhound_core::account::{AccountId, AccountKey};
use realmhound_core::watchlist::Watchlist;

/// Player appearance observed from world updates, kept across party refreshes.
#[derive(Clone, PartialEq)]
struct PartyAppearance {
    class_id: i32,
    skin_id: i32,
    tex1: u32,
    tex2: u32,
    guild: Option<String>,
}

impl PartyAppearance {
    fn apply(&self, member: &mut PartyMemberView) {
        member.class_id = Some(self.class_id);
        member.skin_id = self.skin_id;
        member.tex1 = self.tex1;
        member.tex2 = self.tex2;
        member.guild = self.guild.clone();
    }
}

/// Failure opening a selected profile's database writers during startup.
///
/// Returned by [`PacketProcessor::new_selected`] so selected-profile startup can
/// present a recoverable error instead of running silently without persistence.
#[derive(Debug)]
pub enum ProcessorInitError {
    /// A history database writer could not be opened.
    Database {
        /// Which writer failed (`"combat"` or `"loot"`).
        label: &'static str,
        /// Redacted underlying error detail.
        detail: String,
    },
}

impl std::fmt::Display for ProcessorInitError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ProcessorInitError::Database { label, detail } => {
                write!(f, "failed to open the {label} history database: {detail}")
            }
        }
    }
}

impl std::error::Error for ProcessorInitError {}

/// Current wall-clock time in epoch milliseconds. Used for combat fight timing
/// on events that do not carry a packet timestamp (map change, damage, hits).
fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Extract a JSON string field value: given text containing `"key":"value"`,
/// returns `value`. Minimal, dependency-free parser tolerant of surrounding
/// text and whitespace after the colon.
fn extract_json_string_field(text: &str, key: &str) -> Option<String> {
    let anchor = format!("\"{key}\"");
    let after_key = text.find(&anchor)? + anchor.len();
    let rest = &text[after_key..];
    let colon = rest.find(':')?;
    let after_colon = &rest[colon + 1..];
    let open = after_colon.find('"')? + 1;
    let value = &after_colon[open..];
    let end = value.find('"')?;
    Some(value[..end].to_string())
}

/// The three Lost Halls monuments, in the fixed display order used for the
/// combined Oryx's Sanctuary entry. Each carries its Rune item's display name
/// (for the sprite lookup).
const MONUMENTS: [(&str, &str); 3] = [
    ("Sword", "Sword Rune"),
    ("Shield", "Shield Rune"),
    ("Helmet", "Helmet Rune"),
];

/// A parsed "area unlock" broadcast.
#[derive(Debug)]
enum AreaUnlockMsg {
    /// A single-item pop (Wine Cellar Incantation or Vial of Pure Darkness) that
    /// produces an immediate Live Feed entry.
    Single {
        item_name: &'static str,
        /// Full entry title, e.g. "Wine Cellar unlocked".
        title: &'static str,
        /// Which customized "thank you" template the entry uses.
        kind: AreaUnlockKind,
        popper: String,
    },
    /// A Lost Halls Rune monument activation. These are accumulated (last popper
    /// per monument wins) and only surface as a combined entry on Oryx's
    /// Sanctuary entry.
    Monument {
        /// Index into [`MONUMENTS`] (0 = Sword, 1 = Shield, 2 = Helmet).
        index: usize,
        popper: String,
    },
}

/// Map a dungeon display name to its area-unlock Live Feed entry, or `None` for
/// dungeons that don't produce a pop.
fn dungeon_unlock_single(dungeon: &str, popper: String) -> Option<AreaUnlockMsg> {
    let (item_name, title, kind) = match dungeon.trim() {
        "Wine Cellar" => (
            "Wine Cellar Incantation",
            "Wine Cellar unlocked",
            AreaUnlockKind::Inc,
        ),
        "The Void" => (
            "Vial of Pure Darkness",
            "The Void unlocked",
            AreaUnlockKind::Vial,
        ),
        _ => return None,
    };
    Some(AreaUnlockMsg::Single {
        item_name,
        title,
        kind,
        popper,
    })
}

/// Resolve a monument index from a prefix like "The Shield Monument".
fn monument_index_from_prefix(prefix: &str) -> Option<usize> {
    let rune = prefix
        .trim()
        .strip_prefix("The ")?
        .strip_suffix(" Monument")?;
    MONUMENTS.iter().position(|(k, _)| *k == rune)
}

/// Recognize a plain-text area-unlock broadcast and extract the popper name.
/// Auto-activations are silent (no message), so a missing monument simply has no
/// popper. Returns `None` for anything else.
fn parse_area_unlock(text: &str) -> Option<AreaUnlockMsg> {
    let text = text.trim();
    // "<Dungeon> unlocked by <name>".
    if let Some((dungeon, name)) = text.split_once(" unlocked by ") {
        return dungeon_unlock_single(dungeon, name.trim().to_string());
    }
    // "The <Sword|Shield|Helmet> Monument has been activated by <name>".
    if let Some((prefix, name)) = text.split_once(" has been activated by ") {
        let index = monument_index_from_prefix(prefix)?;
        return Some(AreaUnlockMsg::Monument {
            index,
            popper: name.trim().to_string(),
        });
    }
    None
}

/// Recognize a server death-broadcast line and extract the dead player's name
/// (and killer). RotMG announces every death in an instance, and that broadcast
/// is the reliable death signal for the combat tracker (position-based grave
/// correlation mis-assigns graves when several players die in a tight cluster).
/// Returns `(player, killer)`.
///
/// The server sends the broadcast as the localized stringlist key with its
/// placeholders, never the rendered sentence:
/// `{"k":"s.death","t":{"player":"Yumiho","level":"20","enemy":"Plagued Honey"}}`
/// (`s.death` renders as `{player} died at level {level}, killed by {enemy}`).
/// The already-rendered sentence form is still accepted for robustness, and the
/// packet `name` field is the fallback when it carries the victim (it is
/// `#`-prefixed on server messages).
fn parse_remote_death(sender: &str, text: &str) -> Option<(String, String)> {
    let text = text.trim();

    if text.contains("\"s.death\"") {
        let victim = ["player", "PLAYER", "Player"]
            .into_iter()
            .find_map(|key| extract_json_string_field(text, key))
            .or_else(|| sender_name(sender))?;
        // The killer is context for the log only, so a missing placeholder is fine.
        let killer = ["enemy", "ENEMY", "Enemy"]
            .into_iter()
            .find_map(|key| extract_json_string_field(text, key))
            .unwrap_or_default();
        let victim = victim.trim();
        if victim.is_empty() {
            return None;
        }
        return Some((victim.to_string(), killer.trim().to_string()));
    }

    // The name precedes " died at level "; when the text itself begins with
    // "died at level" the name lives in the packet's sender field instead.
    let (before, after) = if let Some(rest) = text.strip_prefix("died at level ") {
        ("", rest)
    } else {
        text.split_once(" died at level ")?
    };
    // "<level>, killed by <killer>" -- killer is best-effort context only.
    let killer = after
        .split_once(", killed by ")
        .map(|(_, k)| k.trim().trim_end_matches('.').trim().to_string())
        .unwrap_or_default();
    let name = if before.is_empty() {
        sender_name(sender).unwrap_or_default()
    } else {
        before.trim().to_string()
    };
    if name.is_empty() {
        return None;
    }
    Some((name, killer))
}

/// The victim carried in a Text packet's `name` field, if any. Server messages
/// prefix it with `#` (e.g. `#Oryx the Mad God`), which is not part of the name.
fn sender_name(sender: &str) -> Option<String> {
    let name = sender.trim().trim_start_matches('#').trim();
    (!name.is_empty()).then(|| name.to_string())
}

/// - `{"k":"s.dungeon_unlocked_by","t":{"name":"Wine Cellar","player":"Jeff",}}`
/// - `{"k":"s.something_by_player","t":{"name":"The Shield Monument has been activated","player":"MsXepher",}}`
fn parse_area_unlock_json(message: &str) -> Option<AreaUnlockMsg> {
    let name = extract_json_string_field(message, "name")?;
    let player = extract_json_string_field(message, "player")?;
    // Player names can carry a `,<discriminator>` suffix (e.g. "Tiffinia,1cf5").
    let popper = player
        .split(',')
        .next()
        .unwrap_or(&player)
        .trim()
        .to_string();
    if popper.is_empty() {
        return None;
    }
    // Branch on the message key directly rather than extracting the very short
    // `"k"` field, which the lenient extractor could confuse with a stray `k`.
    if message.contains("s.dungeon_unlocked_by") {
        dungeon_unlock_single(&name, popper)
    } else if message.contains("s.something_by_player") {
        let prefix = name.trim().strip_suffix(" has been activated")?;
        let index = monument_index_from_prefix(prefix)?;
        Some(AreaUnlockMsg::Monument { index, popper })
    } else {
        None
    }
}

/// The full packet-processing model. Owns the game session, combat engine,
/// loot tracker, and account data, and emits [`WorkerAction`]s for the worker.
/// Worker-side record of a recent boss callout for alert dedup.
struct RecentBossCallAlert {
    boss_id: i32,
    boss_name: String,
    realm: Option<String>,
    at: std::time::Instant,
}

pub struct PacketProcessor {
    // --- Model (moved out of `RealmHoundApp`) ---
    reassembler: TcpReassembler,
    session: GameSession,
    router: PacketRouter,
    loot_tracker: LootTracker,
    /// Combat History engine: reconstructs boss fights from the packet stream.
    combat: CombatManager,
    /// Single source of truth for the persistent model, including the vault
    /// chests (`regular_vault`/`seasonal_vault`). Both full vault snapshots and
    /// incremental in-session vault moves mutate this directly so they are saved.
    account_data: AccountData,
    /// Explicit persistence binding for `account_data` periodic/final saves.
    account_repository: AccountDataRepository,
    #[cfg(test)]
    _test_account_root: Option<tempfile::TempDir>,
    settings: Arc<RwLock<Settings>>,

    /// Currently playing character id (from CreateSuccess). Owned here so the
    /// character cache (in `account_data`) stays the single source of truth.
    live_char_id: Option<i32>,
    /// Deadline (packet-clock ms) after which an unconfirmed empty `BloodRitual`
    /// spawn snapshot clears the live character's ritual. The stat is re-sent
    /// empty on every zone change while a ritual is active, so only silence after
    /// the empty snapshot means the ritual was switched off. `None` when no ritual
    /// question is open.
    blood_ritual_clear_at: Option<i64>,
    /// Characters whose current ritual came from the live `BloodRitual` stat (or
    /// its live deactivation). An HTTP character-list refresh older than that
    /// observation must not clear it, even when its payload has no ritual id.
    live_blood_ritual_observed: std::collections::HashSet<i32>,
    /// Latest raw local-player stat values (id -> value), accumulated across the
    /// spawn `Update` (full snapshot) and `NewTick` deltas. Base character stats
    /// are derived from these (base = stat - boost) to keep the cached stats and
    /// maxed count current live. Cleared on character load and on death.
    live_stat_raw: std::collections::HashMap<u8, i32>,
    /// Close calls detected but not yet persisted onto their character's tally,
    /// keyed by char id. Retried every tick so a dip is never lost when the
    /// character is momentarily absent from the cache (nexus / reconnect refresh
    /// window) at the moment it is drained from the tracker.
    pending_close_calls_by_char: std::collections::HashMap<i32, u32>,
    /// Fight-card-derived lifetime close-call totals awaiting application, keyed
    /// by char id. Held (merged by max) and retried until the character is
    /// present in the cache, so the retroactive backfill survives a reconnect
    /// refresh window or a not-yet-loaded roster.
    pending_close_call_totals: std::collections::HashMap<i32, i64>,
    /// Authoritative lifetime award totals awaiting application. Missing
    /// characters remain queued across cache refresh windows.
    pending_stat_awards: std::collections::HashMap<i32, (i64, i64, i64)>,
    /// Dedup signature for dungeon callout alert sounds.
    last_dungeon_alert: Option<(i32, String, Vec<String>, Option<String>)>,
    /// Full pet-object status captured at spawn, keyed by the pet's world object
    /// id. A pet's inventory + identity ride only in its spawn `Update`; later
    /// NewTicks are position-only. Detection can latch a tick after the spawn
    /// (the ActivePetUpdate mapping or the map-load proximity latch arrives
    /// later), so we buffer every known pet's spawn status and replay the
    /// detected pet's once the mapping is known, so the initial inventory is not
    /// lost (e.g. a pet equipped in a prior session, or observed at map load).
    pet_object_buffer:
        std::collections::HashMap<i32, realmhound_core::protocol::data::ObjectStatusData>,
    /// Object id whose buffered spawn status has already been applied, so we
    /// enrich a detected pet only once instead of re-emitting slot updates every
    /// tick. Reset when the detected pet changes or is lost.
    enriched_pet_object_id: Option<i32>,

    // --- View bookkeeping ---
    /// Bumps on every character-cache mutation (drives the characters mirror).
    char_view_gen: u64,
    /// Bumps only when character/pet/vault inventories change (not on fame/stat/dust ticks).
    inventory_gen: u64,
    /// Bumps only when wardrobe unlocks or forge blueprints change.
    unlocks_gen: u64,
    /// Bumps on every live-vault mutation (drives vault/Treasury resync).
    vault_view_gen: u64,
    /// Bumps when stored Combat History cards change without a new fight row.
    combat_history_rev: u64,
    /// Bumps when one or more loot drops were recorded or repaired.
    loot_history_rev: u64,
    /// Lossless worker-owned session Live Loot tally and recent list.
    live_loot: LiveLootSnapshot,
    /// Scratch buffer of worker-only side effects emitted for the current batch.
    actions: Vec<WorkerAction>,
    /// Watchlist snapshot for worker-side banlist/watchlist party alerts.
    watchlist: Watchlist,
    /// Per-party-stay dedup state for banlist/watchlist Live Feed alerts.
    party_alert_tracker: PartyAlertTracker,
    /// Test-only record of dispatched events for candidate-buffer replay tests.
    #[cfg(test)]
    dispatched_events: Vec<GameEvent>,
    repaired_combat_dirty: bool,
    repaired_loot_dirty: bool,
    loot_maintenance_log: realmhound_core::maintenance::MaintenanceLog,

    /// Optional raw-packet recorder. Activated at capture start when the
    /// `REALMHOUND_RECORD` env var is set (spike/dev tool for Combat History).
    recorder: Option<CaptureWriter>,

    /// When the player last entered a realm map. Oryx event-spawn taunts for
    /// events already alive are re-broadcast by the server as the client syncs
    /// into the realm; the official client hides these, so we suppress boss
    /// calls that arrive within [`REALM_JOIN_SETTLE`] of entering a realm.
    /// `None` outside a realm (nexus/dungeon) or after a disconnect.
    realm_entered_at: Option<std::time::Instant>,

    /// When the current map was entered (any map type), used to suppress the
    /// initial `Update` object burst from triggering dungeon-portal sounds.
    map_entered_at: Option<std::time::Instant>,

    /// Realm-scoped latch for the Keyper crystal-tower notification. Set when a
    /// "towers appeared" cue fires; reset when The Keyper spawns (the towers
    /// were just destroyed, so the next tower appearance is a genuinely new
    /// wave) and when entering a *different* realm. Suppresses the repeated
    /// tower-entity spawns that re-enter `new_objects` as the player moves
    /// around a realm.
    keyper_towers_announced: bool,

    /// `realm_name` of the realm the Keyper latch currently applies to. Used so
    /// that leaving to a dungeon/nexus and returning to the *same* realm keeps
    /// the latch (no duplicate tower notification), while entering a different
    /// realm re-arms it.
    keyper_realm: Option<String>,
    realm_discovery: RealmDiscovery,

    /// Current realm key for worker-side alert dedup. Mirrors the Live Feed's
    /// parsed realm name; `None` outside a realm.
    current_realm: Option<String>,
    /// Last resolved server name (for worker-side callout assembly).
    server_name: Option<String>,

    /// Recent boss-call alerts, for the same 5s per-realm suppression the Live
    /// Feed applies to visible entries.
    recent_boss_calls: Vec<RecentBossCallAlert>,

    /// Events buffered while the current connection is a tentative (unverified)
    /// main and a saved main account already exists. RotMG opens a fresh socket
    /// per map change, so the real main re-enters this tentative window every
    /// time it changes areas. Everything it emits before its identifying
    /// `Update` verifies is held here and replayed in order the moment it
    /// verifies (so no loot/combat/location/objects are lost), or discarded if
    /// the connection turns out to be a mule. Bounded by [`PENDING_EVENT_CAP`].
    pending_events: Vec<GameEvent>,

    /// Last human popper per Lost Halls monument (index 0 = Sword, 1 = Shield,
    /// 2 = Helmet), accumulated while in Lost Halls. Auto-activations are silent,
    /// so a monument with no message stays `None`. Surfaced as one combined Live
    /// Feed entry on Oryx's Sanctuary entry, then cleared; also cleared when
    /// leaving to any map other than Lost Halls.
    monument_poppers: [Option<String>; 3],

    /// Seasonal battle-pass mission tracker: combines HTTP
    /// definitions/progress with live packet-165 deltas and claim detection.
    mission_tracker: MissionTracker,

    /// The selected account this worker is bound to. Set once at worker spawn;
    /// async completions whose scope names a different account (or `None` here)
    /// are rejected before touching account-scoped state.
    selected_scope: Option<SelectedScope>,
    /// Access token captured from a connection's HELLO, held until that
    /// connection is verified so an unverified/foreign candidate never releases
    /// credentials. Cleared when the candidate is discarded.
    pending_credential: Option<PendingCredential>,
    /// Capture timestamp of the most recent non-terminating **incoming**
    /// (server → client, `src_port == 2050`) TCP segment seen on
    /// `main_connection` (seeded on `HELLO`). Outbound retransmissions on a dead
    /// VPN socket do NOT refresh this, so silent VPN drops without FIN/RST are
    /// detected immediately.
    last_main_incoming_ts: Option<chrono::DateTime<chrono::Utc>>,
    /// Last applied generation for Realm-API account-data completions.
    last_account_gen: u64,
    /// Last applied generation for seasonal-mission completions.
    last_mission_gen: u64,
    /// Released access token with original capture time and account binding.
    token: Option<TokenState>,
    /// Bumps when `token` changes.
    token_gen: u64,
    /// Authoritative party membership (watchlist/sightings stay UI-side).
    party: PartyView,
    /// Authoritative set of currently visible encounters.
    encounters: EncounterSet,
    /// Latest quest fetch, including local redeem completions.
    quests: Option<realmhound_core::protocol::QuestFetchResponsePacket>,
    /// Bumps on quest fetch and redeem completion.
    quest_rev: u64,
    /// Quest most recently redeemed, awaiting its result.
    pending_redeem_quest_id: Option<String>,
    /// Recent recoverable Live Feed events the UI can recover after missing a wake.
    live_events: LiveEventWindow,
    feed: FeedContext,
    realm_close_pending: bool,
    portal_anchor: Option<std::time::Instant>,
    learned_mod_sets: std::collections::HashMap<String, Vec<Vec<String>>>,
    learned_event_tags: crate::panels::live_feed::EventModTagsByDungeon,
    last_learned_fp: Option<i32>,
    portal_spawns: std::collections::HashMap<i32, std::time::Instant>,
    known_appearance: std::collections::HashMap<String, PartyAppearance>,
    /// Monotonic id for `live_events`.
    live_event_seq: u64,
    /// Number of events evicted from the bounded live-event window.
    live_event_evictions: u64,
    /// Whether the current map is a dungeon (for Oryx-lag warnings).
    in_dungeon: bool,
    /// Dust amounts used to detect full transitions.
    dust_state: realmhound_core::dust::DustState,
}

/// The selected account a worker is bound to, used to validate async completions.
#[derive(Debug, Clone)]
struct SelectedScope {
    account_key: AccountKey,
    account_id: AccountId,
}

/// An access token bound to the connection that presented it, pending
/// identity verification of that connection.
struct PendingCredential {
    connection: ConnectionKey,
    token: String,
    captured_at: chrono::DateTime<chrono::Utc>,
}

/// Boss-call taunts received within this window of entering a realm are treated
/// as the server's join-time state replay (not witnessed spawns) and dropped.
const REALM_JOIN_SETTLE: std::time::Duration = std::time::Duration::from_secs(2);

/// Portals already visible when a map loads arrive in the first `Update`; ignore
/// them for this long so entering a busy Nexus/realm does not fire every portal
/// notification at once. Portals opened later in the map still notify.
const PORTAL_MAP_SETTLE: std::time::Duration = std::time::Duration::from_secs(2);

/// Whether a newly observed portal in the player's FOV should play the Dungeons
/// "Portal" notification. Hub maps (Nexus, Bazaar, Guild Hall) are excluded, and
/// the initial map-load object burst is suppressed until [`PORTAL_MAP_SETTLE`].
fn portal_sound_armed(
    map_is_hub: bool,
    map_entered_at: Option<std::time::Instant>,
    now: std::time::Instant,
) -> bool {
    !map_is_hub
        && map_entered_at
            .is_some_and(|entered| now.saturating_duration_since(entered) >= PORTAL_MAP_SETTLE)
}

/// Safety cap on the tentative-connection event buffer. The identifying
/// `Update` normally arrives within the first handful of packets, so this is
/// only a guard against unbounded growth on a connection that never verifies
/// (e.g. a stuck mule); beyond it we stop buffering rather than leak memory.
const PENDING_EVENT_CAP: usize = 4096;
/// How long a tentative candidate may stay unverified before it is discarded.
/// The identifying `Update` normally arrives within a second; a candidate that
/// never identifies itself in this window is dropped so its buffered events are
/// released and the main slot is freed for the next connection.
const IDENTITY_TIMEOUT_MS: i64 = 60_000;

/// How long `main_connection` must receive zero **incoming** server packets
/// before a new `HELLO` on a different socket is treated as a reconnect after a
/// silent network/VPN drop (no FIN/RST) rather than a simultaneous mule client.
/// Live RotMG servers send `NewTick`/`Ping` every ~200 ms (10+ ticks in 2 s).
const STALE_MAIN_CONNECTION_MS: i64 = 2_000;

/// How long after an empty `BloodRitual` spawn snapshot the game has to report the
/// active id before the ritual is treated as switched off. Captures show the id
/// arriving 4-118 ms after the empty spawn, so a deactivation is settled well
/// inside this window, and a slow map load cannot be mistaken for one (see
/// `PacketProcessor::apply_blood_ritual_stat`). A switch-off made while standing
/// still arrives as an empty *delta* and is applied at once, so this only governs
/// the fallback path.
const BLOOD_RITUAL_SETTLE_MS: i64 = 1_500;

impl PacketProcessor {
    /// Build a processor from flat-layout paths, degrading writer failures to
    /// in-memory. Superseded by [`Self::new_selected`] for selected-profile
    /// startup (which opens writers strictly and propagates failures); retained
    /// for reference and non-selected callers.
    #[allow(dead_code)]
    pub fn new(
        settings: Arc<RwLock<Settings>>,
        account_data: AccountData,
        account_repository: AccountDataRepository,
        loot_path: PathBuf,
        combat_path: PathBuf,
        saved_account_id: Option<String>,
        detected_account_name: Option<String>,
    ) -> Self {
        let session = {
            let mut session = GameSession::new();
            session.connection.saved_account_id = saved_account_id;
            session.connection.detected_account_name = detected_account_name;
            session
        };

        let mut combat = CombatManager::new();
        combat.open_database(&combat_path, Some(&loot_path));
        if let Ok(s) = settings.read() {
            combat.set_history_settings(s.combat_history.clone());
        }

        let mut loot_tracker = match combat
            .historical_fight_cutoff()
            .and_then(|cutoff| LootTracker::with_database(&loot_path, Some(&combat_path), cutoff))
        {
            Ok(tracker) => {
                tracing::debug!("[LOOT] Initialized loot tracker with database");
                tracker
            }
            Err(e) => {
                tracing::warn!(
                    "[LOOT] Failed to open database: {}, using in-memory only",
                    e
                );
                LootTracker::new()
            }
        };
        if let Ok(s) = settings.read() {
            loot_tracker.set_tracking_settings(&s.loot_tracking);
        }

        Self {
            reassembler: TcpReassembler::new(),
            session,
            router: PacketRouter::new(),
            loot_tracker,
            combat,
            account_data,
            account_repository,
            #[cfg(test)]
            _test_account_root: None,
            settings,
            live_char_id: None,
            blood_ritual_clear_at: None,
            live_blood_ritual_observed: std::collections::HashSet::new(),
            live_stat_raw: std::collections::HashMap::new(),
            pending_close_calls_by_char: std::collections::HashMap::new(),
            pending_close_call_totals: std::collections::HashMap::new(),
            pending_stat_awards: std::collections::HashMap::new(),
            last_dungeon_alert: None,
            pet_object_buffer: std::collections::HashMap::new(),
            enriched_pet_object_id: None,
            char_view_gen: 0,
            inventory_gen: 0,
            unlocks_gen: 0,
            vault_view_gen: 0,
            combat_history_rev: 0,
            loot_history_rev: 0,
            live_loot: LiveLootSnapshot::default(),
            actions: Vec::new(),
            watchlist: Watchlist::new(),
            party_alert_tracker: PartyAlertTracker::default(),
            #[cfg(test)]
            dispatched_events: Vec::new(),
            repaired_combat_dirty: false,
            repaired_loot_dirty: false,
            loot_maintenance_log: realmhound_core::maintenance::MaintenanceLog::default(),
            recorder: None,
            realm_entered_at: None,
            map_entered_at: None,
            keyper_towers_announced: false,
            keyper_realm: None,
            realm_discovery: RealmDiscovery::default(),
            pending_events: Vec::new(),
            monument_poppers: [None, None, None],
            mission_tracker: MissionTracker::new(),
            selected_scope: None,
            pending_credential: None,
            last_main_incoming_ts: None,
            last_account_gen: 0,
            current_realm: None,
            server_name: None,
            recent_boss_calls: Vec::new(),
            last_mission_gen: 0,
            token: None,
            token_gen: 0,
            party: PartyView::default(),
            encounters: EncounterSet::default(),
            quests: None,
            quest_rev: 0,
            pending_redeem_quest_id: None,
            live_events: LiveEventWindow::default(),
            live_event_seq: 0,
            feed: FeedContext::default(),
            realm_close_pending: false,
            portal_anchor: None,
            learned_mod_sets: std::collections::HashMap::new(),
            learned_event_tags: std::collections::HashMap::new(),
            last_learned_fp: None,
            portal_spawns: std::collections::HashMap::new(),
            known_appearance: std::collections::HashMap::new(),
            live_event_evictions: 0,
            in_dungeon: false,
            dust_state: realmhound_core::dust::DustState::new(),
        }
    }

    /// Build a processor for a validated selected profile, opening the database
    /// writers before any UI reader. The combat writer initializes before the
    /// loot writer because the loot backfill consults the combat database. A
    /// writer failure propagates instead of degrading to in-memory, so a broken
    /// profile never runs silently without persistence.
    #[allow(clippy::too_many_arguments)]
    pub fn new_selected(
        settings: Arc<RwLock<Settings>>,
        account_data: AccountData,
        account_repository: AccountDataRepository,
        loot_path: PathBuf,
        combat_path: PathBuf,
        saved_account_id: Option<String>,
        detected_account_name: Option<String>,
    ) -> Result<Self, ProcessorInitError> {
        let session = {
            let mut session = GameSession::new();
            session.connection.saved_account_id = saved_account_id;
            session.connection.detected_account_name = detected_account_name;
            session
        };

        // Combat writer first: it creates/validates the combat database that the
        // loot writer's backfill correlates against.
        let mut combat = CombatManager::new();
        combat
            .open_database_strict(&combat_path, Some(&loot_path))
            .map_err(|source| ProcessorInitError::Database {
                label: "combat",
                detail: source.to_string(),
            })?;
        if let Ok(s) = settings.read() {
            combat.set_history_settings(s.combat_history.clone());
        }

        let combat_cutoff =
            combat
                .historical_fight_cutoff()
                .map_err(|source| ProcessorInitError::Database {
                    label: "combat",
                    detail: source.to_string(),
                })?;
        // Loot writer second: creates the schema before the UI reader opens.
        let mut loot_tracker =
            LootTracker::with_database(&loot_path, Some(&combat_path), combat_cutoff).map_err(
                |source| ProcessorInitError::Database {
                    label: "loot",
                    detail: source.to_string(),
                },
            )?;
        if let Ok(s) = settings.read() {
            loot_tracker.set_tracking_settings(&s.loot_tracking);
        }

        Ok(Self {
            reassembler: TcpReassembler::new(),
            session,
            router: PacketRouter::new(),
            loot_tracker,
            combat,
            account_data,
            account_repository,
            #[cfg(test)]
            _test_account_root: None,
            settings,
            live_char_id: None,
            blood_ritual_clear_at: None,
            live_blood_ritual_observed: std::collections::HashSet::new(),
            live_stat_raw: std::collections::HashMap::new(),
            pending_close_calls_by_char: std::collections::HashMap::new(),
            pending_close_call_totals: std::collections::HashMap::new(),
            pending_stat_awards: std::collections::HashMap::new(),
            last_dungeon_alert: None,
            pet_object_buffer: std::collections::HashMap::new(),
            enriched_pet_object_id: None,
            char_view_gen: 0,
            inventory_gen: 0,
            unlocks_gen: 0,
            vault_view_gen: 0,
            combat_history_rev: 0,
            loot_history_rev: 0,
            live_loot: LiveLootSnapshot::default(),
            actions: Vec::new(),
            watchlist: Watchlist::new(),
            party_alert_tracker: PartyAlertTracker::default(),
            #[cfg(test)]
            dispatched_events: Vec::new(),
            repaired_combat_dirty: false,
            repaired_loot_dirty: false,
            loot_maintenance_log: realmhound_core::maintenance::MaintenanceLog::default(),
            recorder: None,
            realm_entered_at: None,
            map_entered_at: None,
            keyper_towers_announced: false,
            keyper_realm: None,
            realm_discovery: RealmDiscovery::default(),
            pending_events: Vec::new(),
            monument_poppers: [None, None, None],
            mission_tracker: MissionTracker::new(),
            selected_scope: None,
            pending_credential: None,
            last_main_incoming_ts: None,
            last_account_gen: 0,
            current_realm: None,
            server_name: None,
            recent_boss_calls: Vec::new(),
            last_mission_gen: 0,
            token: None,
            token_gen: 0,
            party: PartyView::default(),
            encounters: EncounterSet::default(),
            quests: None,
            quest_rev: 0,
            pending_redeem_quest_id: None,
            live_events: LiveEventWindow::default(),
            live_event_seq: 0,
            feed: FeedContext::default(),
            realm_close_pending: false,
            portal_anchor: None,
            learned_mod_sets: std::collections::HashMap::new(),
            learned_event_tags: std::collections::HashMap::new(),
            last_learned_fp: None,
            portal_spawns: std::collections::HashMap::new(),
            known_appearance: std::collections::HashMap::new(),
            live_event_evictions: 0,
            in_dungeon: false,
            dust_state: realmhound_core::dust::DustState::new(),
        })
    }

    /// Test-only constructor: in-memory loot tracker, default settings, no disk
    /// or DB side effects. Takes ownership of a pre-populated `account_data`.
    #[cfg(test)]
    fn new_for_test(account_data: AccountData) -> Self {
        let test_account_root = tempfile::tempdir().expect("create account-data test root");
        let account_repository =
            AccountDataRepository::for_profile(test_account_root.path().join("account_data.json"));
        Self {
            reassembler: TcpReassembler::new(),
            session: GameSession::new(),
            router: PacketRouter::new(),
            loot_tracker: LootTracker::new(),
            combat: CombatManager::new(),
            account_data,
            account_repository,
            _test_account_root: Some(test_account_root),
            settings: Arc::new(RwLock::new(Settings::default())),
            live_char_id: None,
            blood_ritual_clear_at: None,
            live_blood_ritual_observed: std::collections::HashSet::new(),
            live_stat_raw: std::collections::HashMap::new(),
            pending_close_calls_by_char: std::collections::HashMap::new(),
            pending_close_call_totals: std::collections::HashMap::new(),
            pending_stat_awards: std::collections::HashMap::new(),
            last_dungeon_alert: None,
            pet_object_buffer: std::collections::HashMap::new(),
            enriched_pet_object_id: None,
            char_view_gen: 0,
            inventory_gen: 0,
            unlocks_gen: 0,
            vault_view_gen: 0,
            combat_history_rev: 0,
            loot_history_rev: 0,
            live_loot: LiveLootSnapshot::default(),
            actions: Vec::new(),
            watchlist: Watchlist::new(),
            party_alert_tracker: PartyAlertTracker::default(),
            #[cfg(test)]
            dispatched_events: Vec::new(),
            repaired_combat_dirty: false,
            repaired_loot_dirty: false,
            loot_maintenance_log: realmhound_core::maintenance::MaintenanceLog::default(),
            recorder: None,
            realm_entered_at: None,
            map_entered_at: None,
            keyper_towers_announced: false,
            keyper_realm: None,
            realm_discovery: RealmDiscovery::default(),
            pending_events: Vec::new(),
            monument_poppers: [None, None, None],
            mission_tracker: MissionTracker::new(),
            selected_scope: None,
            pending_credential: None,
            last_main_incoming_ts: None,
            last_account_gen: 0,
            current_realm: None,
            server_name: None,
            recent_boss_calls: Vec::new(),
            last_mission_gen: 0,
            token: None,
            token_gen: 0,
            party: PartyView::default(),
            encounters: EncounterSet::default(),
            quests: None,
            quest_rev: 0,
            pending_redeem_quest_id: None,
            live_events: LiveEventWindow::default(),
            live_event_seq: 0,
            feed: FeedContext::default(),
            realm_close_pending: false,
            portal_anchor: None,
            learned_mod_sets: std::collections::HashMap::new(),
            learned_event_tags: std::collections::HashMap::new(),
            last_learned_fp: None,
            portal_spawns: std::collections::HashMap::new(),
            known_appearance: std::collections::HashMap::new(),
            live_event_evictions: 0,
            in_dungeon: false,
            dust_state: realmhound_core::dust::DustState::new(),
        }
    }

    // -----------------------------------------------------------------------

    pub fn account_data(&self) -> &AccountData {
        &self.account_data
    }

    /// Build a `LiveVaultData` view from the canonical account vaults.
    ///
    /// The vault chests live inside [`AccountData`] (single source of truth); the
    /// UI panels still consume a `LiveVaultData`, so this materialises one on
    /// demand. Called only when the vault generation bumps, so the clone is rare.
    pub fn live_vault_data(&self) -> LiveVaultData {
        LiveVaultData {
            regular: self.account_data.regular_vault.clone(),
            seasonal: self.account_data.seasonal_vault.clone(),
        }
    }

    pub fn live_char_id(&self) -> Option<i32> {
        self.live_char_id
    }

    /// Project the current encounter's boss fights for the Live Combat overlay,
    /// oldest engagement first, limited to the boss groups Combat History is
    /// set to record.
    pub fn live_fights(&self) -> Vec<std::sync::Arc<LiveFightSnapshot>> {
        self.combat.live_snapshots(now_ms())
    }

    /// The socket of the verified main game-client connection, if one is
    /// currently tracked. Used by the UI to map the connection to its owning
    /// OS process (forge-fire relaunch safeguard). Only returned once the
    /// account is *verified* as the main, so a tentatively-accepted mule/alt
    /// Hello (cleared later on account mismatch) can never unlock the guard.
    pub fn main_connection(&self) -> Option<ConnectionKey> {
        if self.session.connection.is_account_verified() {
            self.session.connection.main_connection
        } else {
            None
        }
    }

    /// Build the latest coalesced view snapshot.
    pub fn view_state(&self) -> ViewState {
        let metrics = self.reassembler.metrics();
        ViewState {
            detected_account_name: self.session.connection.detected_account_name.clone(),
            saved_account_id: self.session.connection.saved_account_id.clone(),
            main_account_status: self.session.connection.main_account_status,
            account_verified: self.session.connection.is_account_verified(),
            ignored_count: self.reassembler.ignored_count(),
            char_view_gen: self.char_view_gen,
            inventory_gen: self.inventory_gen,
            unlocks_gen: self.unlocks_gen,
            vault_view_gen: self.vault_view_gen,
            account_generation: self.account_data.generation(),
            capture_health: metrics.health(),
            capture_gap_skips: metrics.gap_skips,
            capture_bytes_lost: metrics.gap_bytes_lost,
            capture_resyncs: metrics.resyncs,
            capture_packets_dropped: metrics.packets_dropped_unsynced,
            capture_unsync_ms: metrics.total_unsync_duration_ms(),
            capture_queue_drops: metrics.queue_drops,
            capture_decoys_dropped: metrics.decoy_segments_dropped,
            capture_hello_rejected: metrics.hello_candidates_rejected,
            capture_overlap_trimmed: metrics.overlap_bytes_trimmed,
            capture_hello_missing: metrics.hello_missing_detected,
            mission_view_gen: self.mission_tracker.generation(),
            token_gen: self.token_gen,
            party_rev: self.party.rev,
            encounter_rev: self.encounters.rev,
            quest_rev: self.quest_rev,
            live_event_rev: self.live_events.rev,
            feed_rev: self.feed.rev,
            combat_history_rev: self.combat_history_rev,
            loot_history_rev: self.loot_history_rev,
            live_loot_rev: self.live_loot.rev,
            loot_boost_secs: self.session.player.loot_boost_secs,
            map_pauses_boost_timers: self.live_char_id.is_none()
                || self.session.map.pauses_boost_timers(),
        }
    }

    /// Build the current seasonal mission tracklist snapshot for the UI.
    pub fn mission_view(&self) -> MissionView {
        self.mission_tracker.build_view()
    }

    /// The released token with its capture time and account binding, if any.
    pub fn token_state(&self) -> Option<TokenState> {
        self.token.clone()
    }

    /// The authoritative party membership.
    pub fn party_view(&self) -> PartyView {
        self.party.clone()
    }

    /// The authoritative Live Loot session tally & recent drops.
    pub fn live_loot_snapshot(&self) -> LiveLootSnapshot {
        self.live_loot.clone()
    }

    /// Shared settings handle for worker-side side effects.
    pub fn settings_handle(&self) -> Arc<std::sync::RwLock<Settings>> {
        self.settings.clone()
    }

    fn bump_party(&mut self) {
        self.party.rev = self.party.rev.wrapping_add(1);
    }

    fn set_party_members(
        &mut self,
        party_info: &realmhound_core::protocol::IncomingPartyMemberInfoPacket,
    ) {
        self.party.party_id = party_info.party_id;
        self.party.party_name = party_info.description.clone();
        self.party.max_size = party_info.max_size;
        let members: Vec<PartyMemberView> = party_info
            .party_players
            .iter()
            .map(|player| {
                let mut member = PartyMemberView {
                    player_id: player.id,
                    name: player.name.clone(),
                    is_leader: player.id == party_info.leader_id,
                    class_id: None,
                    skin_id: 0,
                    tex1: 0,
                    tex2: 0,
                    guild: None,
                };
                if let Some(appearance) = self.known_appearance.get(&player.name) {
                    appearance.apply(&mut member);
                }
                member
            })
            .collect();
        self.party.members = members;
        self.bump_party();
    }

    fn add_party_member(&mut self, player_id: i16, name: &str) {
        if self.party.members.iter().any(|member| member.name == name) {
            return;
        }
        let mut member = PartyMemberView {
            player_id,
            name: name.to_string(),
            is_leader: false,
            class_id: None,
            skin_id: 0,
            tex1: 0,
            tex2: 0,
            guild: None,
        };
        if let Some(appearance) = self.known_appearance.get(name) {
            appearance.apply(&mut member);
        }
        self.party.members.push(member);
        self.bump_party();
    }

    fn remove_party_member_by_id(&mut self, player_id: i16) {
        let before = self.party.members.len();
        self.party
            .members
            .retain(|member| member.player_id != player_id);
        if self.party.members.len() != before {
            self.bump_party();
        }
    }

    fn remove_party_member_by_name(&mut self, name: &str) {
        let before = self.party.members.len();
        self.party.members.retain(|member| member.name != name);
        if self.party.members.len() != before {
            self.bump_party();
        }
    }

    fn clear_party(&mut self) {
        if !self.party.members.is_empty()
            || self.party.is_local_leader
            || self.party.local_player_name.is_some()
        {
            self.party.members.clear();
            self.party.party_id = 0;
            self.party.party_name.clear();
            self.party.max_size = 0;
            self.party.is_local_leader = false;
            self.party.local_player_name = None;
            self.bump_party();
        }
    }

    /// The authoritative current encounter set.
    pub fn encounter_set(&self) -> EncounterSet {
        self.encounters.clone()
    }

    /// The latest quest state, if a fetch has been seen.
    pub fn quest_view(&self) -> Option<QuestView> {
        self.quests.as_ref().map(|packet| QuestView {
            packet: packet.clone(),
            rev: self.quest_rev,
        })
    }

    /// Recent recoverable Live Feed events for UI recovery.
    pub fn live_event_window(&self) -> LiveEventWindow {
        self.live_events.clone()
    }

    /// Cumulative evictions from the bounded live-event window.
    pub fn live_event_evictions(&self) -> u64 {
        self.live_event_evictions
    }

    /// Record an authoritative Live Feed context update.
    pub(crate) fn record_feed_event(&mut self, event: FeedContextEvent) {
        let now = std::time::Instant::now();
        let portal_anchor = if matches!(&event, FeedContextEvent::Location { .. }) {
            self.portal_anchor.take()
        } else {
            None
        };
        let current = &mut self.feed.current;
        let mut origin_updated = false;
        match &event {
            FeedContextEvent::ServerName(name) => {
                current.server_name = Some(name.clone());
                current.hub_host_hint = Some(now);
                if !current.left_from_dungeon
                    && current.dungeon_entered_at.is_some_and(|at| {
                        now.saturating_duration_since(at)
                            < crate::panels::live_feed::NEXUS_ORIGIN_WINDOW
                    })
                {
                    if let Some(origin) = &mut current.dungeon_origin {
                        origin.server_name = Some(name.clone());
                        origin.entered_from_nexus = true;
                        origin_updated = true;
                    }
                }
            }
            FeedContextEvent::ServerCommand { server, realm } => {
                current.server_name = Some(server.clone());
                if realm.is_none() || current.realm_name != *realm {
                    current.realm_score = None;
                    current.is_score_stale = false;
                    current.realm_closed = false;
                    current.castle_deadline = None;
                }
                current.realm_name = realm.clone();
            }
            FeedContextEvent::Location {
                display_name,
                realm_name,
                current_realm_score,
                max_realm_score,
                is_dungeon,
            } => {
                current.left_from_realm = current.map_is_realm;
                current.left_from_hub = current.map_is_hub;
                current.left_from_dungeon = current
                    .location
                    .as_ref()
                    .is_some_and(|location| location.is_dungeon);
                current.map_is_realm = *max_realm_score > 0;
                current.map_is_hub = crate::panels::live_feed::is_hub_map(display_name);
                let parsed_realm = realm_name
                    .split_once('.')
                    .map(|(_, name)| name)
                    .filter(|name| !name.is_empty())
                    .map(str::to_string);
                let same_realm = parsed_realm.is_some() && current.realm_name == parsed_realm;
                if current.map_is_realm {
                    if !same_realm {
                        current.realm_closed = false;
                        current.castle_deadline = None;
                    }
                    current.realm_score = Some((*current_realm_score, *max_realm_score));
                    current.is_score_stale = false;
                } else if same_realm && current.realm_score.is_some() {
                    current.is_score_stale = true;
                } else {
                    current.realm_score = None;
                    current.is_score_stale = false;
                    current.realm_closed = false;
                    current.castle_deadline = None;
                }
                current.realm_name = parsed_realm;
                if current.map_is_hub {
                    current.hub_host_hint = None;
                }
                current.location = Some(super::contract::FeedLocation {
                    display_name: display_name.clone(),
                    realm_name: realm_name.clone(),
                    current_realm_score: *current_realm_score,
                    max_realm_score: *max_realm_score,
                    is_dungeon: *is_dungeon,
                });
                current.dungeon_origin = is_dungeon.then(|| {
                    let anchor = portal_anchor.filter(|at| {
                        now.saturating_duration_since(*at)
                            < crate::panels::live_feed::DUNGEON_JOIN_WINDOW
                    });
                    let hub_hosted = current.hub_host_hint.take().is_some_and(|at| {
                        now.saturating_duration_since(at)
                            < crate::panels::live_feed::NEXUS_ORIGIN_WINDOW
                    });
                    current.dungeon_entered_at = is_dungeon.then_some(now);
                    super::contract::DungeonOrigin {
                        map_seed: 0,
                        entered_at: Some(now),
                        server_name: current.server_name.clone(),
                        realm_name: current.realm_name.clone(),
                        realm_score_percent: (anchor.is_some() && current.left_from_realm)
                            .then(|| {
                                current.realm_score.map(|(score, max)| {
                                    ((i64::from(score) * 100) / i64::from(max.max(1))).clamp(0, 100)
                                        as i32
                                })
                            })
                            .flatten(),
                        entered_from_nexus: current.left_from_hub
                            || hub_hosted
                            || crate::panels::live_feed::realm_field_is_hub(realm_name),
                        realm_closed: current.realm_closed,
                        portal_anchor: anchor,
                    }
                });
            }
            FeedContextEvent::RealmScore(score) => {
                if let Some((_, max)) = current.realm_score {
                    current.realm_score = Some((*score, max));
                    current.is_score_stale = false;
                }
            }
            FeedContextEvent::RealmClosed => {
                current.realm_closed = true;
                if let Some((_, max)) = current.realm_score {
                    current.realm_score = Some((max, max));
                    current.is_score_stale = false;
                }
                current
                    .castle_deadline
                    .get_or_insert(now + crate::panels::live_feed::CASTLE_TELEPORT_WINDOW);
            }
            FeedContextEvent::DustUpdated {
                amounts,
                is_seasonal,
            } => {
                current.dust = Some((amounts.clone(), *is_seasonal));
            }
            FeedContextEvent::Seasonal(is_seasonal) => {
                current.is_seasonal = Some(*is_seasonal);
            }
            FeedContextEvent::Discovery { .. }
            | FeedContextEvent::PortalSpawned { .. }
            | FeedContextEvent::PortalUsed { .. }
            | FeedContextEvent::DungeonTimerFrozen { .. } => {}
        }
        // One monotonic sequence for both streams; callers merge by it.
        self.live_event_seq = self.live_event_seq.wrapping_add(1);
        self.feed.events.push(FeedContextEntry {
            seq: self.live_event_seq,
            at: chrono::Utc::now(),
            event,
        });
        self.feed.rev = self.feed.rev.wrapping_add(1);
        const WINDOW: usize = 500;
        while self.feed.events.len() > WINDOW {
            if let Some(dropped) = self.feed.events.first() {
                self.feed.dropped_before_seq = dropped.seq;
            }
            self.feed.events.remove(0);
        }
        if origin_updated {
            let origin = self.feed.current.dungeon_origin.clone();
            let callout = self.live_events.events.iter_mut().rev().find_map(|entry| {
                if let LiveEventView::Dungeon {
                    display_name,
                    modifiers,
                    grade,
                    origin: stored,
                    ..
                } = &mut entry.event
                {
                    *stored = origin.clone().unwrap_or_default();
                    Some(WorkerAction::DungeonCallout {
                        display_name: display_name.clone(),
                        modifiers: modifiers.clone(),
                        grade: grade.clone(),
                        origin: origin.clone(),
                    })
                } else {
                    None
                }
            });
            if let Some(callout) = callout {
                self.live_events.rev = self.live_events.rev.wrapping_add(1);
                self.emit(callout);
            }
        }
    }

    /// The worker-owned Live Feed context.
    pub fn feed_context(&self) -> FeedContext {
        let mut feed = self.feed.clone();
        let (enabled, runs) = self.event_mod_learning_settings();
        let mut sets = self.learned_mod_sets.clone();
        let mut tags = self.learned_event_tags.clone();
        crate::panels::live_feed::reconcile_event_mod_tags(
            &mut sets,
            &mut tags,
            std::time::SystemTime::now(),
            enabled,
            runs,
        );
        feed.learned_mod_sets = sets;
        feed.learned_event_tags = tags;
        feed.current.discovery_scope = self.realm_discovery.scope();
        feed.current.discovery_reset_at = self.realm_discovery.reset_at();
        feed.current.discoveries = self.realm_discovery.state();
        feed
    }

    /// Take the "realm just closed" edge (clears the automatic callout).
    pub fn take_realm_close(&mut self) -> bool {
        std::mem::take(&mut self.realm_close_pending)
    }

    /// Copy world-update appearance onto the authoritative party members, so the
    /// party panel never needs queued events for their skins or guild.
    fn observe_party_appearance(
        &mut self,
        update: &realmhound_core::protocol::packets::UpdatePacket,
    ) {
        use realmhound_core::loot::class_ids;
        use realmhound_core::protocol::data::StatType;

        let mut changed = false;
        for obj in &update.new_objects {
            let class_id = obj.object_type as i32;
            if !class_ids::is_player_class(class_id) {
                continue;
            }
            let mut name_opt: Option<&str> = None;
            let mut skin_id = 0i32;
            let mut tex1 = 0u32;
            let mut tex2 = 0u32;
            let mut guild_opt: Option<&str> = None;
            for s in &obj.status.stats {
                match s.stat_type {
                    StatType::Name => name_opt = s.string_stat_value.as_deref(),
                    StatType::SkinId => skin_id = s.stat_value,
                    StatType::Texture1 => tex1 = s.stat_value as u32,
                    StatType::Texture2 => tex2 = s.stat_value as u32,
                    StatType::GuildName => {
                        guild_opt = s.string_stat_value.as_deref().filter(|g| !g.is_empty());
                    }
                    _ => {}
                }
            }
            let Some(name_str) = name_opt else {
                continue;
            };
            let appearance = PartyAppearance {
                class_id,
                skin_id,
                tex1,
                tex2,
                guild: guild_opt.map(str::to_string),
            };
            // Keep sightings even before they join, so a party list refresh can
            // hydrate them; cap size to prevent unbounded growth in long sessions.
            const MAX_KNOWN_APPEARANCE: usize = 1024;
            if self.known_appearance.len() >= MAX_KNOWN_APPEARANCE
                && !self.known_appearance.contains_key(name_str)
            {
                let party_names: std::collections::HashSet<&str> =
                    self.party.members.iter().map(|m| m.name.as_str()).collect();
                self.known_appearance
                    .retain(|k, _| party_names.contains(k.as_str()));
            }
            if let Some(existing) = self.known_appearance.get_mut(name_str) {
                if *existing != appearance {
                    *existing = appearance.clone();
                }
            } else {
                self.known_appearance
                    .insert(name_str.to_string(), appearance.clone());
            }
            let Some(member) = self.party.members.iter_mut().find(|m| m.name == name_str) else {
                continue;
            };
            let member_changed = member.class_id != Some(appearance.class_id)
                || member.skin_id != appearance.skin_id
                || member.tex1 != appearance.tex1
                || member.tex2 != appearance.tex2
                || member.guild != appearance.guild;
            if member_changed {
                appearance.apply(member);
                changed = true;
            }
        }
        if changed {
            self.bump_party();
        }
    }

    fn event_mod_learning_settings(&self) -> (bool, usize) {
        self.settings
            .read()
            .map(|s| {
                (
                    s.live_feed.learn_event_mods,
                    s.live_feed.learn_event_mods_runs.clamp(
                        *realmhound_core::settings::LEARN_EVENT_MOD_RUNS_RANGE.start(),
                        *realmhound_core::settings::LEARN_EVENT_MOD_RUNS_RANGE.end(),
                    ) as usize,
                )
            })
            .unwrap_or((
                false,
                realmhound_core::settings::LEARN_EVENT_MOD_RUNS_DEFAULT as usize,
            ))
    }

    /// Record a dungeon entry's modifier set for learned event mods.
    pub(crate) fn remember_dungeon_mods(&mut self, dungeon: &str, tokens: &[String]) {
        self.remember_dungeon_mods_at(dungeon, tokens, std::time::SystemTime::now());
    }

    pub(crate) fn remember_dungeon_mods_at(
        &mut self,
        dungeon: &str,
        tokens: &[String],
        now: std::time::SystemTime,
    ) {
        let (enabled, runs) = self.event_mod_learning_settings();
        crate::panels::live_feed::remember_dungeon_mods_tracked(
            &mut self.learned_mod_sets,
            &mut self.learned_event_tags,
            dungeon,
            tokens,
            now,
            enabled,
            runs,
        );
        crate::panels::live_feed::reconcile_event_mod_tags(
            &mut self.learned_mod_sets,
            &mut self.learned_event_tags,
            now,
            enabled,
            runs,
        );
        self.feed.rev = self.feed.rev.wrapping_add(1);
    }

    /// Origin inputs shared with the displayed dungeon callout:
    /// `(left_from_realm, left_from_hub, realm_score_percent)`.
    #[cfg(test)]
    pub fn callout_origin(&self) -> (bool, bool, Option<i32>) {
        let current = &self.feed.current;
        let score = current.realm_score.map(|(score, max)| {
            ((i64::from(score) * 100) / i64::from(max.max(1))).clamp(0, 100) as i32
        });
        (current.left_from_realm, current.left_from_hub, score)
    }

    /// Event-added modifier tokens currently removed from callouts for `dungeon`.
    pub fn learned_event_mods(&self, dungeon: &str, enabled: bool, runs: usize) -> Vec<String> {
        self.learned_event_mods_at(dungeon, enabled, runs, std::time::SystemTime::now())
    }

    fn learned_event_mods_at(
        &self,
        dungeon: &str,
        enabled: bool,
        runs: usize,
        now: std::time::SystemTime,
    ) -> Vec<String> {
        crate::panels::live_feed::effective_event_mods(
            &self.learned_mod_sets,
            &self.learned_event_tags,
            dungeon,
            enabled,
            runs,
            now,
        )
    }

    pub(crate) fn record_live_event(&mut self, event: LiveEventView) {
        self.live_event_seq = self.live_event_seq.wrapping_add(1);
        self.live_events.events.push(LiveEventEntry {
            seq: self.live_event_seq,
            at: chrono::Utc::now(),
            event,
        });
        self.live_events.rev = self.live_events.rev.wrapping_add(1);
        // Bounded recovery window; `dropped_before_seq` makes the gap visible.
        const WINDOW: usize = 500;
        while self.live_events.events.len() > WINDOW {
            if let Some(dropped) = self.live_events.events.first() {
                self.live_events.dropped_before_seq = dropped.seq;
            }
            self.live_events.events.remove(0);
            self.live_event_evictions = self.live_event_evictions.wrapping_add(1);
        }
    }

    fn add_encounter(&mut self, object_id: i32, object_type: u16, name: String) {
        if self
            .encounters
            .encounters
            .iter()
            .any(|encounter| encounter.object_id == object_id)
        {
            return;
        }
        self.encounters.encounters.push(EncounterView {
            object_id,
            object_type,
            name,
        });
        self.encounters.rev = self.encounters.rev.wrapping_add(1);
    }

    fn remove_encounter(&mut self, object_id: i32) {
        let before = self.encounters.encounters.len();
        self.encounters
            .encounters
            .retain(|encounter| encounter.object_id != object_id);
        if self.encounters.encounters.len() != before {
            self.encounters.rev = self.encounters.rev.wrapping_add(1);
        }
    }

    fn clear_encounters(&mut self) {
        if !self.encounters.encounters.is_empty() {
            self.encounters.encounters.clear();
            self.encounters.rev = self.encounters.rev.wrapping_add(1);
        }
    }

    /// Advance elapsed mission cooldowns before publishing or applying packets.
    pub fn expire_mission_cooldowns(&mut self) -> bool {
        self.mission_tracker.expire_cooldowns(now_ms() / 1000)
    }

    /// Bind this worker to its selected account. Async completions are validated
    /// against this scope; called once at worker spawn before the loop starts.
    pub fn set_selected_scope(&mut self, account_key: AccountKey, account_id: AccountId) {
        self.selected_scope = Some(SelectedScope {
            account_key,
            account_id,
        });
    }

    /// Whether an async completion's scope names the currently selected account.
    /// With no bound scope (non-selected / legacy callers) identity is enforced
    /// elsewhere, so this permits the completion.
    fn scope_matches_selected(&self, scope: &AccountOperationScope) -> bool {
        match &self.selected_scope {
            Some(sel) => {
                scope.account_key == sel.account_key && scope.expected_account_id == sel.account_id
            }
            None => true,
        }
    }

    /// Release a token captured from a now-verified connection, emitting it to
    /// the UI so refreshes may use it. Only releases when the token is still
    /// bound to the current main connection; no-op otherwise.
    fn release_pending_credential(&mut self) {
        let bound_to_main = matches!(
            (&self.pending_credential, self.session.connection.main_connection),
            (Some(cred), Some(main)) if cred.connection == main
        );
        if bound_to_main {
            if let Some(cred) = self.pending_credential.take() {
                if let Some(scope) = &self.selected_scope {
                    // A re-captured identical token keeps its original capture
                    // time and generation: a map change must not make the token
                    // look freshly issued.
                    let unchanged = self.token.as_ref().is_some_and(|t| {
                        t.token == cred.token && &t.account_id == &scope.account_id
                    });
                    if !unchanged {
                        self.token = Some(TokenState {
                            token: cred.token.clone(),
                            captured_at: cred.captured_at,
                            account_id: scope.account_id.clone(),
                        });
                        self.token_gen = self.token_gen.wrapping_add(1);
                    }
                }
                self.emit(WorkerAction::AccessTokenCaptured(cred.token));
            }
        }
    }

    /// Discard a tentative candidate that is unverified (not positively foreign):
    /// drop its buffered events and captured token and free the main slot so the
    /// next HELLO can retry. Unlike a mismatch this does not ignore the socket,
    /// so a slow-but-legitimate main can still recover on its next connection.
    fn discard_unverified_candidate(&mut self) {
        self.pending_events.clear();
        self.pending_credential = None;
        self.session.on_account_mismatch();
    }

    /// Discard the tentative candidate if it has stayed unverified past the
    /// identity timeout. Returns whether a candidate was discarded (so the caller
    /// can publish the resulting state change). Verified mains never time out.
    pub fn tick_identity(&mut self) -> bool {
        self.check_identity_timeout(now_ms())
    }

    fn check_identity_timeout(&mut self, now_ms: i64) -> bool {
        if self.session.connection.is_account_verified() {
            return false;
        }
        if let Some(since) = self.session.connection.candidate_since_ms {
            if now_ms.saturating_sub(since) >= IDENTITY_TIMEOUT_MS {
                tracing::debug!("[ACCOUNT] Identity timeout; discarding unverified candidate.");
                self.discard_unverified_candidate();
                return true;
            }
        }
        false
    }

    // -----------------------------------------------------------------------
    // Lifecycle / control
    // -----------------------------------------------------------------------

    /// Reset session + reassembler state for a fresh capture.
    pub fn on_capture_start(&mut self) {
        self.current_realm = None;
        self.in_dungeon = false;
        self.map_entered_at = None;
        let reset = self.realm_discovery.reset(false);
        self.emit_realm_discovery(reset);
        self.session.reset_for_capture();
        self.reassembler.clear();
        self.start_recorder_if_enabled();
    }

    /// Forget realm instances when capture stops.
    pub fn on_capture_stop(&mut self) {
        self.current_realm = None;
        self.in_dungeon = false;
        self.map_entered_at = None;
        let reset = self.realm_discovery.reset(false);
        self.emit_realm_discovery(reset);
    }

    /// Emit a realm discovery, dispatching its alert sound first so the alert
    /// does not depend on a UI frame.
    fn emit_realm_discovery(&mut self, update: super::realm_discovery::DiscoveryEvent) {
        use super::realm_discovery::{DiscoveryEvent, CRYSTAL_TYPE, JAILER_TYPE, TOTALIA_TYPE};
        let trigger = match &update {
            DiscoveryEvent::Discovered {
                object_id,
                object_type: JAILER_TYPE,
                notify: true,
                ..
            } => Some((JAILER_TYPE, "Spectral Jailer", Some(*object_id))),
            DiscoveryEvent::Discovered {
                object_type: CRYSTAL_TYPE,
                notify: true,
                ..
            }
            | DiscoveryEvent::CrystalMessage { notify: true, .. } => {
                Some((CRYSTAL_TYPE, "Mysterious Crystal", None))
            }
            DiscoveryEvent::Discovered {
                object_type: TOTALIA_TYPE,
                notify: true,
                ..
            } => Some((TOTALIA_TYPE, "Totalia the Malevolent", None)),
            _ => None,
        };
        if let Some((boss_id, name, instance_id)) = trigger {
            tracing::info!(
                "[BOSS_CALL] discovery: boss_id={} name={:?} instance_id={:?} scope={} server={:?} realm={:?} event={:?}",
                boss_id,
                name,
                instance_id,
                self.realm_discovery.scope(),
                self.feed.current.server_name,
                self.feed.current.realm_name,
                update
            );
            self.play_realm_event_sound(boss_id, name, instance_id);
        }
        self.record_feed_event(FeedContextEvent::Discovery {
            scope: self.realm_discovery.scope(),
            event: update,
        });
    }

    /// Play the configured sound for a matching dungeon ping or FOV portal.
    fn play_dungeon_sound(
        &mut self,
        dungeon: &str,
        kind: realmhound_core::settings::DungeonTriggerKind,
    ) {
        let settings = match self.settings.read() {
            Ok(settings) => settings.sound.dungeons.clone(),
            Err(_) => return,
        };
        if let Some(trigger) = crate::dungeon_sound::resolve(&settings, dungeon, kind) {
            self.emit(WorkerAction::Audio(AudioCommand::PlayEvent {
                sound: crate::dungeon_sound::DUNGEON_SOUND,
                custom_key: trigger.custom_key,
                instance_id: None,
                volume: trigger.volume,
            }));
        }
    }

    /// Play a realm-event sound for a boss call when its section is enabled.
    fn play_realm_event_sound(&mut self, boss_id: i32, text: &str, instance_id: Option<i32>) {
        let events = match self.settings.read() {
            Ok(settings) => settings.sound.realm_events.clone(),
            Err(_) => return,
        };
        use realmhound_core::settings::EventMode;
        let any_enabled = events.veteran.mode != EventMode::None
            || events.adept.mode != EventMode::None
            || events.seasonal.mode != EventMode::None
            || events.alien.enabled;
        if !any_enabled {
            return;
        }
        let sets = crate::realm_event_sound::EventSets::from_assets();
        if let Some(trigger) = crate::realm_event_sound::resolve(&events, boss_id, text, &sets) {
            tracing::info!(
                "[BOSS_CALL] sound matched: boss_id={} text={:?} instance_id={:?} sound={:?} custom_key={:?} volume={}",
                boss_id,
                text,
                instance_id,
                trigger.sound,
                trigger.custom_key,
                trigger.volume
            );
            self.emit(WorkerAction::Audio(AudioCommand::PlayEvent {
                sound: trigger.sound,
                custom_key: trigger.custom_key,
                instance_id,
                volume: trigger.volume,
            }));
        } else {
            tracing::info!(
                "[BOSS_CALL] sound skipped: boss_id={} text={:?} instance_id={:?} (no matching section/override)",
                boss_id,
                text,
                instance_id
            );
        }
    }

    /// Apply the Live Feed's 5s per-realm boss-call suppression on the worker.
    fn should_play_boss_call(&mut self, boss_id: i32, boss_name: &str) -> bool {
        const WINDOW: std::time::Duration = std::time::Duration::from_secs(5);
        let now = std::time::Instant::now();
        self.recent_boss_calls
            .retain(|call| now.duration_since(call.at) <= WINDOW);
        if self.recent_boss_calls.iter().any(|call| {
            call.boss_id == boss_id
                && call.boss_name == boss_name
                && call.realm == self.current_realm
        }) {
            return false;
        }
        self.recent_boss_calls.push(RecentBossCallAlert {
            boss_id,
            boss_name: boss_name.to_string(),
            realm: self.current_realm.clone(),
            at: now,
        });
        true
    }

    /// Start a raw-packet recorder when `REALMHOUND_RECORD` is set. The value may
    /// be a file path; otherwise a timestamped file under the captures dir is
    /// used. Spike/dev tool for the Combat History feature.
    fn start_recorder_if_enabled(&mut self) {
        let Some(val) = std::env::var_os("REALMHOUND_RECORD") else {
            return;
        };
        if val.is_empty() || val == "0" {
            return;
        }
        let path = if val == "1" {
            let name = format!(
                "capture_{}.rhcap",
                chrono::Utc::now().format("%Y-%m-%d_%H-%M-%S")
            );
            realmhound_core::capture::captures_dir().join(name)
        } else {
            let p = std::path::PathBuf::from(&val);
            if p.is_absolute() {
                p
            } else {
                realmhound_core::capture::captures_dir().join(p)
            }
        };
        self.start_recorder_at(path);
    }

    /// Start a raw-packet recorder writing a timestamped file to the captures
    /// directory. Returns the file path when the writer opened successfully.
    pub fn start_recorder(&mut self) -> Option<PathBuf> {
        let name = format!(
            "capture_{}.rhcap",
            chrono::Utc::now().format("%Y-%m-%d_%H-%M-%S")
        );
        self.start_recorder_at(realmhound_core::capture::captures_dir().join(name))
    }

    /// Start a raw-packet recorder at an explicit path, replacing any current
    /// recorder.
    fn start_recorder_at(&mut self, path: PathBuf) -> Option<PathBuf> {
        match CaptureWriter::create(&path) {
            Ok(w) => {
                tracing::info!(
                    "[RECORD] Recording raw packets to {}",
                    realmhound_core::logging::redact_path(&path)
                );
                self.recorder = Some(w);
                Some(path)
            }
            Err(e) => {
                tracing::warn!(
                    "[RECORD] Failed to open capture file {}: {}",
                    realmhound_core::logging::redact_path(&path),
                    e
                );
                None
            }
        }
    }

    /// Stop the raw-packet recorder, flushing any buffered frames.
    pub fn stop_recorder(&mut self) {
        if self.recorder.take().is_some() {
            tracing::info!("[RECORD] Stopped raw-packet recording");
        }
    }

    /// Update capture-queue drop count (called by the worker each batch).
    pub fn update_queue_drops(&mut self, queue_drops: u64) {
        let metrics = self.reassembler.metrics_mut();
        if queue_drops > metrics.queue_drops {
            metrics.last_degraded_event = Some(std::time::Instant::now());
        }
        metrics.queue_drops = queue_drops;
    }

    /// Apply a UI-origin control message.
    pub fn apply_control(&mut self, msg: ControlMsg) {
        match msg {
            ControlMsg::ClearIgnored => {
                self.reassembler.clear_ignored();
            }
            ControlMsg::SetCaptureRecording(on) => {
                if on {
                    if self.recorder.is_none() {
                        self.start_recorder();
                    }
                } else {
                    self.stop_recorder();
                }
            }
            ControlMsg::SetLootTrackingSettings(settings) => {
                self.loot_tracker.set_tracking_settings(&settings);
            }
            ControlMsg::SetCombatHistorySettings(settings) => {
                self.combat.set_history_settings(settings);
            }
            ControlMsg::SetCharacterLabel { char_id, label } => {
                self.account_data.characters_mut().set_label(char_id, label);
                // Bump account generation (not just dirty) so the Treasury panel,
                // which resyncs its character cache on account_generation, refreshes.
                self.account_data.bump_generation();
                self.char_view_gen += 1;
            }
            ControlMsg::RemoveCharacter(char_id) => {
                self.account_data.characters_mut().remove_character(char_id);
                self.account_data.bump_generation();
                self.char_view_gen += 1;
                self.inventory_gen += 1;
            }
            ControlMsg::MoveCharacter {
                char_id,
                to_index,
                seasonal,
            } => {
                self.account_data
                    .characters_mut()
                    .move_character(char_id, to_index, seasonal);
                self.account_data.bump_generation();
                self.char_view_gen += 1;
            }
            ControlMsg::ApplyApiAccountData(data, scope) => {
                // Reject stale or foreign-account completions before touching any
                // account-scoped state; only a strictly newer generation for the
                // selected account may apply.
                if !self.scope_matches_selected(&scope) || scope.generation <= self.last_account_gen
                {
                    tracing::warn!("[ACCOUNT] Rejected stale/non-selected ApplyApiAccountData.");
                    return;
                }
                self.last_account_gen = scope.generation;
                // Reject the whole payload if the character list belongs to a
                // different account (mule/alt); otherwise exaltations, vault and
                // account-wide stats would be overwritten with the wrong data.
                if !self
                    .account_data
                    .characters_mut()
                    .update_from_api(&data.characters, data.account_id.as_deref())
                {
                    return;
                }
                let chars_count = data.characters.len();
                let vault_count = data.vault.chest_count();
                let gifts_count = data.gifts.count();
                let exalts_count = data.exaltation_stats.len();
                // The character list reports each character's Blood Ritual, which is
                // what makes the ritual known for characters that are not the live
                // one. The list can lag behind the live status, so a
                // live observation (set or cleared) takes precedence over it.
                let live_char_id = self.live_char_id;
                let mut challenge_changed = false;
                for char in &data.characters {
                    let is_live = Some(char.char_id) == live_char_id;
                    // The Crucible marker is never taken from this list, in either
                    // direction: it is only ever *set* by the character's own live
                    // CRUCIBLE stat, and cleared by that same stat or a new season's
                    // definitions. The list's `CrucibleActive` flag
                    // is stale, so preserving the live-detected value in
                    // `update_from_api` is what matters here.
                    //
                    // The live `BloodRitual` stat is fresher than any HTTP request
                    // that started before it was observed. Give it precedence: do
                    // not let an older list clear (or overwrite) it, including when
                    // the list has no ritual id at all.
                    let live_observed =
                        is_live && self.live_blood_ritual_observed.contains(&char.char_id);
                    if !(is_live && (char.blood_ritual_id.is_some() || live_observed)) {
                        let ritual_id = char.blood_ritual_id.as_deref().unwrap_or("");
                        challenge_changed |= self
                            .account_data
                            .characters_mut()
                            .set_blood_ritual_for_char(Some(char.char_id), ritual_id);
                    }
                }
                // Re-derive the per-character flags from the recorded ids, so the
                // new season's tiers govern a roster that was already cached.
                challenge_changed |= self.account_data.characters_mut().sync_blood_ritual_flags();
                // The character list is how a ritual already running at login becomes
                // known; push the roster's state once it has been folded in, so a
                // fight fought under it carries it.
                self.push_local_snapshot();
                if challenge_changed {
                    self.account_data.mark_dirty();
                }
                self.account_data.characters_mut().exaltation_stats = data.exaltation_stats;
                self.account_data.characters_mut().account_accelerators = data.accelerators;
                // A refresh can change this character's class, exaltations,
                // crucible marker or ritual tier; the engine needs the new
                // multipliers before the next hit.
                self.sync_shot_damage_bonus();
                self.account_data.max_num_chars = data.max_num_chars;
                self.account_data.next_char_slot_price = data.next_char_slot_price;
                self.account_data.owned_skins_count = data.owned_skins_count;
                // char/list is authoritative for the wardrobe (skins + emotes)
                // and the regular forge unlocks; the pet-skin list comes from its
                // own endpoint, and anything learned live (pet skins via
                // ReskinUnlock, the seasonal forge list via packet 120) is kept.
                if !data.owned_skin_ids.is_empty()
                    || !data.owned_emote_ids.is_empty()
                    || !data.owned_pet_skin_ids.is_empty()
                {
                    let mut ids: Vec<i32> = data
                        .owned_skin_ids
                        .iter()
                        .chain(data.owned_emote_ids.iter())
                        .chain(data.owned_pet_skin_ids.iter())
                        .copied()
                        .collect();
                    ids.extend(self.account_data.owned_wardrobe_ids.iter().copied());
                    ids.sort_unstable();
                    ids.dedup();
                    self.account_data.owned_wardrobe_ids = std::sync::Arc::new(ids);
                }
                if !data.regular_forge_blueprints.is_empty() {
                    self.account_data.unlocked_blueprints_regular =
                        std::sync::Arc::new(data.regular_forge_blueprints.clone());
                }
                self.unlocks_gen += 1;
                self.inventory_gen += 1;
                if data.account_credits.is_some()
                    || data.account_fame.is_some()
                    || data.account_star.is_some()
                {
                    let update = realmhound_core::account_stats::AccountStatsUpdate {
                        stars: data.account_star,
                        account_fame: data.account_fame,
                        gold: data.account_credits,
                        ..Default::default()
                    };
                    self.account_data.update_account_stats(&update);
                }
                self.account_data.bump_generation();
                self.char_view_gen += 1;
                tracing::info!(
                    "[ACCOUNT] API refresh applied: chars={} vault={} gifts={} exalts={}",
                    chars_count,
                    vault_count,
                    gifts_count,
                    exalts_count
                );
            }
            ControlMsg::ApplyMissionData {
                defs,
                progress,
                scope,
            } => {
                // Reject stale or foreign-account completions before binding the
                // tracklist to the current main account.
                if !self.scope_matches_selected(&scope) || scope.generation <= self.last_mission_gen
                {
                    tracing::warn!("[MISSIONS] Rejected stale/non-selected ApplyMissionData.");
                    return;
                }
                self.last_mission_gen = scope.generation;
                // Bind to the current main account first so a stale/mule fetch
                // can't populate the main's tracklist.
                self.mission_tracker
                    .set_account(self.session.connection.detected_account_name.clone());
                if let Some(defs) = defs {
                    self.mission_tracker.apply_definitions(defs);
                }
                if let Some(progress) = progress {
                    self.mission_tracker.apply_player_missions(progress);
                }
            }
            ControlMsg::SetWatchlist(watchlist) => {
                self.watchlist = watchlist;
            }
            ControlMsg::ResetLiveLoot => {
                self.live_loot.reset();
            }
            // Capture-lifecycle messages are handled by the worker loop, not the
            // processor; ignore them here for exhaustiveness.
            ControlMsg::StartCapture(_)
            | ControlMsg::StopCapture
            | ControlMsg::Shutdown
            | ControlMsg::SetLiveDemand(_)
            | ControlMsg::StartHistoricalMaintenance => {}
        }
    }

    /// Borrow the bound `AccountDataRepository` (used by the worker's async saver).
    pub fn account_repository(&self) -> &AccountDataRepository {
        &self.account_repository
    }

    /// Monotonic dirty sequence of `account_data` for async persistence tracking.
    pub fn account_dirty_seq(&self) -> u64 {
        self.account_data.dirty_seq()
    }

    /// Clear `account_data`'s dirty flag if no newer mutations occurred since `saved_seq`.
    pub fn mark_account_saved_if_current(&mut self, saved_seq: u64) {
        if self.account_data.dirty_seq() == saved_seq {
            self.account_data.clear_dirty();
        }
    }

    /// Periodic save: persists `account_data` if dirty. Returns whether a save
    /// was attempted (so the caller can reset its timer) and surfaces the error
    /// so the caller can record it in health; the save itself is unchanged.
    pub fn save_account_if_dirty(&mut self) -> Result<bool, String> {
        if !self.account_data.is_dirty() {
            return Ok(false);
        }
        #[cfg(feature = "latency-diagnostics")]
        let started = std::time::Instant::now();
        let result = self
            .account_data
            .save_and_clear_dirty(&self.account_repository);
        if let Err(e) = &result {
            tracing::warn!("[ACCOUNT] Periodic save failed: {}", e);
        }
        #[cfg(feature = "latency-diagnostics")]
        self.log_account_storage_latency("account_periodic_save", started.elapsed());
        result.map(|()| true).map_err(|e| e.to_string())
    }

    /// Save `account_data` on exit, surfacing the error so a relaunch can abort.
    pub fn save_account_on_exit(&mut self) -> std::io::Result<()> {
        #[cfg(feature = "latency-diagnostics")]
        let started = std::time::Instant::now();
        match self.account_data.save(&self.account_repository) {
            Ok(()) => {
                #[cfg(feature = "latency-diagnostics")]
                self.log_account_storage_latency("account_exit_save", started.elapsed());
                tracing::debug!("[ACCOUNT] Saved account data on exit");
                Ok(())
            }
            Err(e) => {
                #[cfg(feature = "latency-diagnostics")]
                self.log_account_storage_latency("account_exit_save", started.elapsed());
                tracing::warn!("[ACCOUNT] Failed to save account data on exit: {}", e);
                Err(e)
            }
        }
    }

    #[cfg(feature = "latency-diagnostics")]
    fn log_account_storage_latency(&self, operation: &str, duration: std::time::Duration) {
        if duration >= std::time::Duration::from_millis(100) {
            tracing::warn!(
                "[LATENCY][STORAGE] operation={} duration_ms={} character_count={} \
                 vault_item_count={}",
                operation,
                duration.as_millis(),
                self.account_data.characters.characters.len(),
                self.account_data.regular_vault.vault_item_count()
                    + self.account_data.seasonal_vault.vault_item_count()
            );
        }
    }

    /// Fold deferred combat tallies onto the character cache: this-tick close
    /// calls, close-call backfill from persisted cards, and lifetime stat awards.
    fn fold_deferred_combat(&mut self) {
        // Buffer per character and retry so a close call is never lost while the
        // character is momentarily absent from the cache (nexus / reconnect).
        let close_calls = self.combat.take_pending_close_calls();
        if close_calls > 0 {
            if let Some(char_id) = self.live_char_id {
                *self.pending_close_calls_by_char.entry(char_id).or_insert(0) += close_calls;
            }
        }
        if !self.pending_close_calls_by_char.is_empty() {
            let mut applied = false;
            self.pending_close_calls_by_char.retain(|&char_id, count| {
                if self
                    .account_data
                    .characters_mut()
                    .add_close_calls(char_id, *count)
                {
                    applied = true;
                    false
                } else {
                    true
                }
            });
            if applied {
                self.account_data.mark_dirty();
                self.char_view_gen += 1;
            }
        }

        // Backfill from persisted fight cards (raise only); merge by max and hold
        // any whose character is not cached yet.
        for (char_id, total) in self.combat.take_pending_close_call_totals() {
            let slot = self.pending_close_call_totals.entry(char_id).or_insert(0);
            *slot = (*slot).max(total);
        }
        if !self.pending_close_call_totals.is_empty() {
            let mut changed = false;
            self.pending_close_call_totals.retain(|&char_id, total| {
                match self
                    .account_data
                    .characters_mut()
                    .reconcile_close_calls(char_id, *total)
                {
                    CloseCallSync::Raised => {
                        changed = true;
                        false
                    }
                    CloseCallSync::Unchanged => false,
                    CloseCallSync::Missing => true,
                }
            });
            if changed {
                self.account_data.mark_dirty();
                self.char_view_gen += 1;
            }
        }

        // Apply authoritative lifetime award totals (absolute, idempotent), and
        // retain characters that are temporarily absent from the cache.
        self.pending_stat_awards
            .extend(self.combat.take_pending_stat_awards());
        if !self.pending_stat_awards.is_empty() {
            let mut changed = false;
            self.pending_stat_awards
                .retain(|&char_id, (lone, last, most)| {
                    match self
                        .account_data
                        .characters_mut()
                        .set_stat_awards(char_id, *lone, *last, *most)
                    {
                        StatAwardSync::Updated => {
                            changed = true;
                            false
                        }
                        StatAwardSync::Unchanged => false,
                        StatAwardSync::Missing => true,
                    }
                });
            if changed {
                self.account_data.mark_dirty();
                self.char_view_gen += 1;
            }
        }
    }

    /// The combat tracker's recent fights, split for loot attribution: the bosses
    /// it scored as killed, and every *other* boss fight seen in the instance
    /// (recorded as Escaped). Only the Mark rule reads the escaped ones, since a
    /// guaranteed Mark proves its boss died even when the kill itself was never
    /// observed (party-scaled HP plus a burst death, or a late join).
    fn recent_boss_fights_for_loot(&self) -> (Vec<RecentBossKill>, Vec<RecentBossKill>) {
        let mut kills = Vec::new();
        let mut escaped = Vec::new();
        for fight in self.combat.tracker().recent_fights() {
            if fight.boss_object_type <= 0 {
                continue;
            }
            let record = RecentBossKill {
                map_seed: fight.map_seed,
                object_type: fight.boss_object_type,
                name: fight.boss_name.clone(),
                started_at_ms: fight.started_at,
                ended_at_ms: fight.ended_at,
            };
            if fight.killed {
                kills.push(record);
            } else {
                escaped.push(record);
            }
        }
        (kills, escaped)
    }

    /// Terminal drain before shutdown: finalize in-flight fights, fold their
    /// tallies, and flush loot buffers. Finalize runs before the fold (reverse of
    /// the live-tick order) so a fight ending at shutdown still contributes.
    pub fn final_drain(&mut self) {
        let now = now_ms();
        self.combat.on_tick(now);
        self.fold_deferred_combat();

        let (recent_kills, recent_fights) = self.recent_boss_fights_for_loot();
        self.loot_tracker.set_recent_boss_kills(recent_kills);
        self.loot_tracker.set_recent_boss_fights(recent_fights);
        self.loot_tracker.flush_pending(now as u64);
    }

    /// Checkpoint and close the per-account databases, leaving no `-wal` tail.
    pub fn close_databases(&mut self) -> Result<(), DbCloseError> {
        self.combat
            .close()
            .map_err(|e| DbCloseError::Combat(e.to_string()))?;
        self.loot_tracker
            .close()
            .map_err(|e| DbCloseError::Loot(e.to_string()))?;
        Ok(())
    }

    /// Propagate the live player's observed alive fame into the character cache
    /// so the Characters panel updates as fame increases, not only after a full
    /// account refresh. No-op unless the fame actually rose, so the
    /// dirty flag and char view generation only bump on a real change.
    fn sync_live_fame(&mut self) {
        if let Some(char_id) = self.live_char_id {
            if let Some(fame) = self.loot_tracker.current_player_fame() {
                if self
                    .account_data
                    .characters_mut()
                    .update_fame(char_id, fame)
                {
                    self.account_data.mark_dirty();
                    self.char_view_gen += 1;
                }
            }
        }
    }

    /// Fold the live character's `BloodRitual` stat into the character cache.
    ///
    /// The stat rides the player's own status as a string holding the active
    /// tier's definition id. The two ways it arrives mean different things:
    ///
    /// - A **delta** (a `NewTick` status) is the server saying the stat changed, so
    ///   an empty delta is a deactivation and the ritual is cleared at once.
    /// - A **spawn** carries the character's whole stat set and is re-sent empty on
    ///   every zone change *even while a ritual is active*, so an empty spawn only
    ///   schedules a check: when one is active the game follows it with the real id
    ///   within a few milliseconds, and only silence past the deadline means "none"
    ///   (see [`Self::settle_blood_ritual`]).
    fn apply_blood_ritual_stat(&mut self, id: &str, from_spawn: bool, now_ms: i64) {
        if !id.trim().is_empty() {
            // A live value answers the question an empty spawn asked.
            self.blood_ritual_clear_at = None;
            if let Some(char_id) = self.live_char_id {
                self.live_blood_ritual_observed.insert(char_id);
            }
            if self
                .account_data
                .characters_mut()
                .set_live_blood_ritual(self.live_char_id, id)
            {
                self.push_local_snapshot();
                self.sync_shot_damage_bonus();
                self.account_data.mark_dirty();
                self.char_view_gen += 1;
            }
            return;
        }
        if from_spawn {
            self.blood_ritual_clear_at = Some(now_ms + BLOOD_RITUAL_SETTLE_MS);
            return;
        }
        self.blood_ritual_clear_at = None;
        self.clear_live_blood_ritual();
    }

    /// Resolve an empty `BloodRitual` spawn once it has settled: an active ritual is
    /// always reported as an id right after the empty snapshot, so silence means it
    /// was switched off (or never was on).
    fn settle_blood_ritual(&mut self, now_ms: i64) {
        let Some(deadline) = self.blood_ritual_clear_at else {
            return;
        };
        if now_ms < deadline {
            return;
        }
        self.blood_ritual_clear_at = None;
        self.clear_live_blood_ritual();
    }

    /// Drop the live character's ritual and re-derive the shot multipliers from it.
    fn clear_live_blood_ritual(&mut self) {
        if let Some(char_id) = self.live_char_id {
            self.live_blood_ritual_observed.insert(char_id);
        }
        if self
            .account_data
            .characters_mut()
            .clear_live_blood_ritual(self.live_char_id)
        {
            self.push_local_snapshot();
            self.sync_shot_damage_bonus();
            self.account_data.mark_dirty();
            self.char_view_gen += 1;
        }
    }
    /// Push the live character's Blood Ritual, Crucible and pet into the combat
    /// engine, so a fight finalised from here on can be stamped with the state it
    /// was fought under.
    ///
    /// None of the three rides the wire as a numeric stat the engine can see: the
    /// ritual arrives as a string stat, the crucible as a marker, and a pet's
    /// identity (skin, and the name that goes with it) lives only in the account
    /// cache -- which is exactly what the ATTRIBUTES panel reads. Pushing it here
    /// on every change (and every tick, so nothing depends on a state change having
    /// been observed through one particular packet) keeps the engine's copy
    /// current; the fight's own record is what the card reads back, which is what
    /// stops it following the character's state *now*. That was the bug: a fight
    /// fought with a ritual on showed none, and switching a ritual off later
    /// rewrote a fight that had been fought with it on.
    fn push_local_snapshot(&mut self) {
        let Some(char_id) = self.live_char_id else {
            return;
        };
        let (blood_ritual, crucible, pet_skin, pet_type) = {
            let cache = &self.account_data.characters;
            let Some(character) = cache.find_any_character(char_id) else {
                return;
            };
            // The pet ATTRIBUTES shows. Its type id is what the wire reports for a
            // pet, so it is what tells the character's own pet in the world from
            // everyone else's; the sprite to draw is its skin, or its type where it
            // has none -- the same choice ATTRIBUTES makes.
            let pet = character
                .pet_instance_id
                .and_then(|id| cache.resolve_pet_identity(id, character.seasonal));
            (
                // The tier id, not just "on": the character's recorded tier is
                // cleared when the ritual is switched off, so a fight keeps the id
                // it was fought under and the card resolves the definition from it.
                cache.blood_ritual_for_char(char_id).map(|tier| tier.id),
                character.crucible_active,
                pet.map(|p| if p.skin > 0 { p.skin } else { p.pet_type })
                    .unwrap_or(0),
                pet.map(|p| p.pet_type).unwrap_or(0),
            )
        };
        self.combat
            .tracker_mut()
            .set_local_snapshot(blood_ritual, crucible, pet_skin, pet_type);
    }

    /// Push the live character's shot damage multipliers into the combat engine:
    /// the class mastery from exaltations and the seasonal challenge multipliers
    /// (Crucible x Blood Ritual tier). None of these ride the wire during a fight,
    /// so the engine can only learn them from here; resolving them through the
    /// same helper the theoretical DPS page uses is what keeps the two readouts
    /// on the same numbers.
    fn sync_shot_damage_bonus(&mut self) {
        let bonus = self
            .live_char_id
            .and_then(|char_id| self.account_data.characters.find_character(char_id))
            .map(|ch| {
                let cache = &self.account_data.characters;
                let mastery_dmg_pct = cache
                    .exaltation_stats
                    .get(&(ch.class_id as i32))
                    .map(|ex| mastery_dmg_tenths(ex) as f32 / 10.0)
                    .unwrap_or(0.0);
                // The Crucible season buffs apply only to characters carrying
                // the marker, exactly as the character panel reads them.
                let crucible = ch
                    .crucible_active
                    .then(|| cache.active_crucible.as_ref())
                    .flatten();
                shot_damage_bonus(
                    mastery_dmg_pct,
                    crucible,
                    cache.blood_ritual_for_char(ch.char_id).as_ref(),
                )
            })
            .unwrap_or_else(ShotDamageBonus::none);
        self.combat.set_shot_damage_bonus(bonus);
    }

    /// Merge the local player's stats from a status snapshot/delta into the raw
    /// accumulator, then derive base character stats (`base = stat - boost`) and
    /// push them into the cache so the maxed count and derived stats stay current
    /// live -- not only after an API refresh. No-op until the base HP stat has
    /// been observed (a full spawn snapshot) and the live character is known.
    fn merge_live_stats(&mut self, status: &realmhound_core::protocol::data::ObjectStatusData) {
        use realmhound_core::protocol::data::StatType;
        let Some(char_id) = self.live_char_id else {
            return;
        };
        let mut touched = false;
        for s in &status.stats {
            match StatType::from_id(s.stat_type_id) {
                StatType::MaxHP
                | StatType::MaxMP
                | StatType::Attack
                | StatType::Defense
                | StatType::Speed
                | StatType::Dexterity
                | StatType::Vitality
                | StatType::Wisdom
                | StatType::MaxHPBoost
                | StatType::MaxMPBoost
                | StatType::AttackBoost
                | StatType::DefenseBoost
                | StatType::SpeedBoost
                | StatType::DexterityBoost
                | StatType::VitalityBoost
                | StatType::WisdomBoost => {
                    self.live_stat_raw.insert(s.stat_type_id, s.stat_value);
                    touched = true;
                }
                _ => {}
            }
        }
        if !touched || !self.live_stat_raw.contains_key(&(StatType::MaxHP as u8)) {
            return;
        }
        let get = |id: StatType| self.live_stat_raw.get(&(id as u8)).copied().unwrap_or(0);
        let base = |stat: StatType, boost: StatType| (get(stat) - get(boost)).max(0);
        let stats = realmhound_core::vault::CachedStats {
            max_hp: base(StatType::MaxHP, StatType::MaxHPBoost),
            max_mp: base(StatType::MaxMP, StatType::MaxMPBoost),
            attack: base(StatType::Attack, StatType::AttackBoost),
            defense: base(StatType::Defense, StatType::DefenseBoost),
            speed: base(StatType::Speed, StatType::SpeedBoost),
            dexterity: base(StatType::Dexterity, StatType::DexterityBoost),
            vitality: base(StatType::Vitality, StatType::VitalityBoost),
            wisdom: base(StatType::Wisdom, StatType::WisdomBoost),
        };
        if self
            .account_data
            .characters_mut()
            .update_live_stats(char_id, &stats)
        {
            self.account_data.mark_dirty();
            self.char_view_gen += 1;
        }
    }

    // -----------------------------------------------------------------------
    // Pipeline
    // -----------------------------------------------------------------------

    /// Whether lifecycle updates are waiting to be forwarded without packets.
    /// Replace the processor's watchlist snapshot (called on worker startup).
    pub fn set_watchlist(&mut self, watchlist: Watchlist) {
        self.watchlist = watchlist;
    }

    pub fn has_pending_actions(&self) -> bool {
        !self.actions.is_empty()
    }

    /// Take loot insert failures since the last call for health reporting.
    pub fn drain_loot_persistence_errors(&mut self) -> Vec<String> {
        self.loot_tracker.drain_persistence_errors()
    }

    /// Test-only: queue a chat log action so worker-side persistence can be
    /// tested without crafting an encrypted chat packet.
    #[cfg(test)]
    pub(crate) fn queue_chat_for_test(&mut self, message: ChatMessage) {
        self.emit(WorkerAction::ChatLog(message));
    }

    pub fn historical_maintenance_batch(&mut self) -> Result<(bool, bool), String> {
        if !self
            .combat
            .has_legacy_repairs()
            .map_err(|error| error.to_string())?
        {
            if let Some(db) = self.loot_tracker.database_mut() {
                if !db
                    .awaits_combat_completion()
                    .map_err(|error| error.to_string())?
                    || self
                        .combat
                        .loot_completion_repairs_complete()
                        .map_err(|error| error.to_string())?
                {
                    let (changed, pending) = db
                        .historical_repair_batch_logged(&mut self.loot_maintenance_log)
                        .map_err(|error| error.to_string())?;
                    self.repaired_loot_dirty |= changed;
                    if !pending
                        && db.read_compat_epoch().unwrap_or(0)
                            < realmhound_core::compat::CURRENT_EPOCH
                        && db.pending_work().is_ok_and(|summary| summary.is_complete())
                    {
                        if let Err(err) =
                            db.stamp_compat_epoch(realmhound_core::compat::CURRENT_EPOCH)
                        {
                            tracing::warn!("[COMPAT] Failed to stamp active loot DB: {err}");
                        }
                    }
                    if changed || pending {
                        return Ok((changed, true));
                    }
                } else {
                    self.loot_maintenance_log.deferred(
                        "loot-023-combat-final",
                        "waiting for Combat kill-proof repairs",
                    );
                }
            }
        }
        let char_ids: Vec<_> = self
            .account_data
            .characters
            .characters
            .iter()
            .chain(self.account_data.characters.dead_characters.iter())
            .map(|c| c.char_id)
            .collect();
        let result = self
            .combat
            .historical_maintenance_batch(&char_ids)
            .map_err(|e| e.to_string())?;
        self.fold_deferred_combat();
        self.repaired_combat_dirty |= result.0;
        Ok(result)
    }

    pub fn loot_history_rev(&self) -> u64 {
        self.loot_history_rev
    }

    pub fn combat_history_rev(&self) -> u64 {
        self.combat_history_rev
    }

    pub fn publish_repaired_history(&mut self) {
        if std::mem::take(&mut self.repaired_combat_dirty) {
            self.combat_history_rev = self.combat_history_rev.wrapping_add(1);
        }
        if std::mem::take(&mut self.repaired_loot_dirty) {
            self.loot_history_rev = self.loot_history_rev.wrapping_add(1);
        }
    }

    /// Reset per-map ephemeral state shared by `MapChanged` and
    /// `handle_main_disconnect`, preventing stale buffers from leaking across
    /// map transitions or disconnects.
    fn reset_map_state(&mut self) {
        self.clear_encounters();
        self.portal_spawns.clear();
        self.pet_object_buffer.clear();
        self.enriched_pet_object_id = None;
        let party_names: std::collections::HashSet<&str> =
            self.party.members.iter().map(|m| m.name.as_str()).collect();
        self.known_appearance
            .retain(|k, _| party_names.contains(k.as_str()));
    }

    /// Clear live-session state when the main connection closes (FIN/RST) or
    /// is superseded after going silent (e.g. VPN tunnel teardown without FIN/RST).
    fn handle_main_disconnect(&mut self) {
        self.reset_map_state();
        self.known_appearance.clear();
        self.loot_tracker.on_disconnect();
        self.session.on_disconnect();
        self.last_main_incoming_ts = None;
        self.live_char_id = None;
        self.live_stat_raw.clear();
        self.live_blood_ritual_observed.clear();
        self.blood_ritual_clear_at = None;
        self.char_view_gen += 1;
        self.combat.on_disconnect(now_ms());
        self.forward_dungeon_freeze();
        self.realm_entered_at = None;
        self.map_entered_at = None;
        let reset = self.realm_discovery.reset(false);
        self.emit_realm_discovery(reset);
        self.pending_events.clear();
        self.pending_credential = None;
    }

    /// Process a batch of raw captured packets, returning the worker-local
    /// side effects to execute.
    pub fn process_available(&mut self, raw_packets: Vec<RawPacket>) -> Vec<WorkerAction> {
        realmhound_core::prof_function!();
        for raw_packet in raw_packets {
            if let Some(rec) = self.recorder.as_mut() {
                if let Err(e) = rec.write(&raw_packet) {
                    tracing::error!("[RECORD] Failed to write capture frame: {}", e);
                    self.recorder = None;
                }
            }
            // Parse TCP segment
            if let Some(segment) = parse_tcp_segment(&raw_packet) {
                // Track server IP from incoming packets (server port is 2050).
                // Only front-end/nexus IPs are present in the server-name table;
                // in-realm and dungeon game-world hosts use different unmapped
                // backend IPs in the same region. So an unmapped IP is almost
                // always a same-region backend host, not a different server: keep
                // the last known name rather than clearing it.
                if segment.src_port == 2050 {
                    let (seg_key, _) = ConnectionKey::from_packet(
                        segment.src_ip,
                        segment.src_port,
                        segment.dst_ip,
                        segment.dst_port,
                        2050,
                    );
                    // Only the verified main connection -- or true bootstrap on a
                    // brand-new install with no saved account yet -- may drive the
                    // toolbar server name. A returning user's server updates only
                    // once the connection verifies as the main, so a mule's server
                    // (or a segment arriving between the main's sockets) never
                    // overwrites it.
                    let is_main = self.session.connection.main_connection == Some(seg_key)
                        && self.session.connection.is_account_verified();
                    let bootstrap = self.session.connection.main_connection.is_none()
                        && self.session.connection.saved_account_id.is_none();
                    let new_ip = segment.src_ip;
                    if (is_main || bootstrap) && self.session.connection.server_ip != Some(new_ip) {
                        self.session.connection.server_ip = Some(new_ip);
                        if let Some(name) = ip_to_server_name(new_ip) {
                            tracing::info!("[SERVER] Connected to {} ({})", name, new_ip);
                            self.server_name = Some(name.to_string());
                            self.record_feed_event(FeedContextEvent::ServerName(name.to_string()));
                        } else {
                            tracing::info!("[SERVER] Unknown server IP: {} (int={}) - not in the server-name table", new_ip, u32::from_be_bytes(new_ip.octets()) as i32);
                        }
                    }
                }

                // Multi-client isolation: track main connection liveness and detect disconnect
                if let Some(main_key) = self.session.connection.main_connection {
                    let (seg_key, _) = ConnectionKey::from_packet(
                        segment.src_ip,
                        segment.src_port,
                        segment.dst_ip,
                        segment.dst_port,
                        2050,
                    );
                    if seg_key == main_key {
                        if segment.flags.fin || segment.flags.rst {
                            if segment.flags.rst {
                                tracing::warn!("[CAPTURE] Main connection reset (RST)");
                            } else {
                                tracing::debug!("[CAPTURE] Main connection closed (FIN)");
                            }
                            self.handle_main_disconnect();
                        } else if segment.src_port == 2050 {
                            // Only incoming server traffic proves the socket is
                            // still alive; outbound retransmissions on a dead
                            // VPN tunnel must not refresh liveness.
                            self.last_main_incoming_ts = Some(segment.timestamp);
                        }
                    }
                }

                // Process through reassembler
                let packets = self.reassembler.process_segment(&segment);

                for packet in packets {
                    if let Some(rec) = self.recorder.as_mut() {
                        if let Err(e) = rec.classify_packet(&packet) {
                            tracing::error!("[RECORD] Failed to write classified frames: {}", e);
                            self.recorder = None;
                        }
                    }
                    // Parse packet for processing
                    let parsed = parse_packet_for_processing(&packet);

                    if let Some(ref parsed) = parsed {
                        // Pre-routing: Hello multi-client isolation
                        // Decision logic lives in GameSession; reassembler action stays here.
                        if let ParsedPacket::Hello(hello) = parsed {
                            let (conn_key, _) = ConnectionKey::from_packet(
                                packet.src_ip,
                                packet.src_port,
                                packet.dst_ip,
                                packet.dst_port,
                                2050,
                            );

                            // If the previous main connection vanished silently (e.g. VPN
                            // tunnel teardown without FIN/RST), release it so the new
                            // connection isn't permanently rejected as a mule/alt.
                            if let Some(existing) = self.session.connection.main_connection {
                                if existing != conn_key {
                                    if let Some(last_ts) = self.last_main_incoming_ts {
                                        let silent_ms = packet
                                            .timestamp
                                            .signed_duration_since(last_ts)
                                            .num_milliseconds();
                                        if silent_ms >= STALE_MAIN_CONNECTION_MS {
                                            tracing::info!(
                                                "[ACCOUNT] Previous main connection {} had no server traffic for {}ms \
                                                 (VPN/network drop without FIN/RST); releasing for {}",
                                                existing,
                                                silent_ms,
                                                conn_key
                                            );
                                            self.handle_main_disconnect();
                                        }
                                    }
                                }
                            }

                            match self.session.evaluate_hello(conn_key) {
                                HelloAction::Accept { needs_verification } => {
                                    self.last_main_incoming_ts = Some(packet.timestamp);
                                    tracing::debug!(
                                        "[ACCOUNT] Tentative main connection: {} (verification={})",
                                        conn_key,
                                        needs_verification
                                    );
                                    // New tentative connection: drop anything
                                    // buffered for a prior connection so stale
                                    // events can't replay onto the wrong account.
                                    self.pending_events.clear();
                                    if needs_verification {
                                        self.session.connection.candidate_since_ms = Some(now_ms());
                                    }
                                    // Bind the token to this candidate; release
                                    // it only once the candidate is verified.
                                    if !hello.access_token.is_empty() {
                                        self.pending_credential = Some(PendingCredential {
                                            connection: conn_key,
                                            token: hello.access_token.clone(),
                                            captured_at: chrono::Utc::now(),
                                        });
                                    }
                                    if self.session.connection.is_account_verified() {
                                        self.release_pending_credential();
                                    }
                                }
                                HelloAction::Reject => {
                                    self.reassembler.ignore_connection(&conn_key);
                                    tracing::debug!(
                                        "[ACCOUNT] Ignoring secondary connection: {}",
                                        conn_key
                                    );
                                    continue;
                                }
                                HelloAction::Reconnect => {
                                    self.last_main_incoming_ts = Some(packet.timestamp);
                                    // Same-socket re-HELLO: rebind the token and
                                    // release it only if this socket is verified.
                                    if !hello.access_token.is_empty() {
                                        self.pending_credential = Some(PendingCredential {
                                            connection: conn_key,
                                            token: hello.access_token.clone(),
                                            captured_at: chrono::Utc::now(),
                                        });
                                        if self.session.connection.is_account_verified() {
                                            self.release_pending_credential();
                                        }
                                    }
                                }
                            }
                        }

                        // --- Multi-client hard isolation (per-connection) ---
                        // A verified main lives on exactly one socket, and every
                        // global broadcast (key pops, area unlocks) arrives on
                        // that socket. Any packet from a *different* socket is a
                        // secondary client (mule/alt) -- including one that was
                        // already connected before capture began, whose Hello and
                        // CreateSuccess were never observed and whose account
                        // identity therefore can't be extracted from its Updates.
                        // The Hello-reject path can't catch such a connection
                        // until it happens to re-Hello, so drop its packets here
                        // to stop them leaking onto the main's UI.
                        let (pkt_conn, _) = ConnectionKey::from_packet(
                            packet.src_ip,
                            packet.src_port,
                            packet.dst_ip,
                            packet.dst_port,
                            2050,
                        );
                        if self.session.connection.is_foreign_connection(pkt_conn) {
                            continue;
                        }

                        // Seasonal mission packets aren't routed into
                        // GameEvents; feed them straight into the tracker. Only
                        // applied on a verified main so an unverified/tentative
                        // candidate (possibly a mule) can't mutate the main's
                        // account-scoped mission state before it identifies itself.
                        if self.session.connection.is_account_verified() {
                            match parsed {
                                ParsedPacket::Unknown165(p) => {
                                    let entries =
                                        realmhound_core::api::parse_prog_string(&p.unknown_string);
                                    for entry in entries {
                                        self.mission_tracker.apply_prog(&entry);
                                    }
                                }
                                ParsedPacket::ClaimMission(p) => {
                                    self.mission_tracker.record_claim_request(
                                        p.request_id,
                                        p.season_id,
                                        p.mission_positional_idx,
                                    );
                                }
                                ParsedPacket::Unknown164(p) => {
                                    self.mission_tracker
                                        .confirm_claim(p.unknown_byte1, p.unknown_byte2 != 0);
                                }
                                _ => {}
                            }
                        }

                        // Moonlight Village's Leisurely Mode is announced with a
                        // server notification when the group consumes a Tofu
                        // Delicacy; the run's card is labelled with it. Notifications
                        // are not routed into GameEvents, so feed it straight in.
                        if let ParsedPacket::Notification(notification) = parsed {
                            if realmhound_core::assets::is_mv_leisurely_mode_notification(
                                &notification.message,
                            ) {
                                self.combat.on_mv_leisurely_mode();
                            }
                        }

                        // Route through PacketRouter (all packet types)
                        match self.router.route(parsed, &mut self.session) {
                            RouteResult::Routed(events) => {
                                for event in events {
                                    self.dispatch_event(event);
                                }
                            }
                            RouteResult::Unmapped => {
                                // All known packet types are now routed.
                                // This branch only fires for truly unknown packets.
                            }
                        }
                    }
                }
            }
        }

        if let Some(rec) = self.recorder.as_mut() {
            // Do not commit unresolved outgoing frames on a batch boundary: a
            // Hello can complete in the next batch.
            if let Err(e) = rec.flush_buffered() {
                tracing::error!("[RECORD] Failed to flush capture: {}", e);
                self.recorder = None;
            }
        }

        // Keep mission tracking bound to the current main account so a mule's
        // packets (already filtered above) or an account switch never bleed in.
        self.mission_tracker
            .set_account(self.session.connection.detected_account_name.clone());

        std::mem::take(&mut self.actions)
    }

    /// Queue a worker-local side effect.
    fn emit(&mut self, action: WorkerAction) {
        self.actions.push(action);
    }

    /// Evaluate banlist/watchlist alerts for a party event and emit any
    /// resulting Live Feed entries and audio cues.
    fn evaluate_party_alerts(&mut self, event: &GameEvent) {
        if self.party.rev != self.party_alert_tracker.last_party_rev {
            self.party_alert_tracker.sync_party(&self.party);
        }
        let local_leader = self.party.is_local_leader;
        let (party_settings, banlist_sound, watchlist_sound) = self
            .settings
            .read()
            .map(|s| {
                (
                    s.party.clone(),
                    s.sound.banlist_check,
                    s.sound.watchlist_check,
                )
            })
            .unwrap_or_default();
        let outcome = party_alerts(
            &self.watchlist,
            &party_settings,
            &mut self.party_alert_tracker,
            event,
            local_leader,
        );
        for alert in outcome.alerts {
            self.record_live_event(alert);
        }
        if outcome.banlist_alerted && banlist_sound {
            self.emit(WorkerAction::Audio(AudioCommand::Play(
                SoundType::BanlistCheck,
            )));
        }
        if outcome.watchlist_alerted && watchlist_sound {
            self.emit(WorkerAction::Audio(AudioCommand::Play(
                SoundType::WatchlistCheck,
            )));
        }
    }

    /// Emit the combined Lost Halls Rune-monument entry from the accumulated
    /// per-monument poppers, if at least one monument was activated by a real
    /// player (all-auto runs are silent and produce nothing). Ordered
    /// Sword, Shield, Helmet; the panel thanks each unique popper using the
    /// current custom template.
    fn flush_monument_entry(&mut self) {
        let show = self
            .settings
            .read()
            .map(|s| s.live_feed.show_area_unlocks)
            .unwrap_or(false);
        if !show {
            return;
        }
        let mgr = realmhound_core::assets::get_asset_manager();
        let mut contributions: Vec<(i32, String)> = Vec::new();
        // (rune type lowercased, popper) for each monument popped by a non-local player.
        let mut eligible: Vec<(String, String)> = Vec::new();
        for (idx, (rune_key, item_name)) in MONUMENTS.iter().enumerate() {
            if let Some(popper) = self.monument_poppers[idx].clone() {
                let item_id = mgr.object_id_for_name(item_name).unwrap_or(0);
                contributions.push((item_id, popper.clone()));
                if !self.is_local_player(&popper) {
                    eligible.push((rune_key.to_lowercase(), popper));
                }
            }
        }
        if contributions.is_empty() {
            return;
        }
        self.record_live_event(LiveEventView::AreaUnlock {
            title: "Sanctuary runes".to_string(),
            kind: AreaUnlockKind::Runes,
            contributions: contributions.clone(),
            thanks: eligible.clone(),
        });
        self.emit(WorkerAction::AreaUnlock {
            title: "Sanctuary runes".to_string(),
            kind: AreaUnlockKind::Runes,
            contributions,
            thanks: eligible,
        });
    }

    /// Case-insensitive match of a name against the local player's detected name.
    fn is_local_player(&self, name: &str) -> bool {
        self.session
            .connection
            .detected_account_name
            .as_deref()
            .map(|me| me.eq_ignore_ascii_case(name.trim()))
            .unwrap_or(false)
    }

    /// Build the enchantment-notification context for a batch of loot drops:
    /// the current settings snapshot plus the enchant catalog, resolved once so
    /// a burst of drops doesn't re-clone the catalog per drop. Returns `None`
    /// when no category is enabled.
    fn enchant_sound_context(
        &self,
    ) -> Option<(
        realmhound_core::settings::EnchantmentSounds,
        Vec<realmhound_core::assets::EnchantCatalogEntry>,
    )> {
        let settings = self.settings.read().ok()?.sound.enchantments.clone();
        if !crate::enchant_sound::any_enabled(&settings) {
            return None;
        }
        let catalog = realmhound_core::assets::get_asset_manager().enchant_catalog();
        Some((settings, catalog))
    }

    /// Play enchantment notification sounds for a new loot drop, if any
    /// of its item enchants match a configured tiered / unique-awakened entry.
    fn play_enchant_sounds(
        &mut self,
        drop: &realmhound_core::loot::ProcessedLootDrop,
        settings: &realmhound_core::settings::EnchantmentSounds,
        catalog: &[realmhound_core::assets::EnchantCatalogEntry],
    ) {
        let ids: Vec<i32> = drop
            .items
            .iter()
            .flat_map(|it| it.enchant_ids.iter().copied())
            .collect();
        if ids.is_empty() {
            return;
        }
        for trigger in crate::enchant_sound::resolve(settings, &ids, catalog) {
            self.emit(WorkerAction::Audio(AudioCommand::PlayEvent {
                sound: crate::enchant_sound::ENCHANT_SOUND,
                custom_key: trigger.custom_key,
                instance_id: None,
                volume: trigger.volume,
            }));
        }
    }

    /// Apply a live active-pet change to the character cache and vault panel.
    ///
    /// Remaps the current character's pet instance id so live pet-inventory
    /// updates land on the newly equipped pet without waiting for an API
    /// refresh. Only applied on the verified main account to avoid a
    /// mule/alt connection persisting pet state.
    fn apply_active_pet(&mut self, instance_id: i32) {
        let verified = self.session.connection.is_account_verified();
        if instance_id <= 0 || !verified {
            return;
        }
        let Some(char_id) = self.session.player.char_id else {
            return;
        };
        let changed = self
            .account_data
            .characters_mut()
            .set_active_pet(char_id, instance_id);
        if changed {
            self.account_data.bump_generation();
            self.char_view_gen += 1;
            // The instance mapping just changed, so re-apply the detected pet's
            // buffered spawn status onto the freshly mapped instance: a pet's
            // full inventory + identity ride only in its spawn `Update`, which
            // may be processed before this ActivePetUpdate established the
            // mapping (pets equipped in a prior session emit no live deltas).
            self.enriched_pet_object_id = None;
            self.enrich_detected_pet();
        }
    }

    /// Once a pet is detected (its world object id is known), replay the full
    /// spawn status buffered for that object so its inventory + identity land
    /// even though detection latched a tick after the spawn `Update` that
    /// carried them. Applied at most once per detected pet.
    fn enrich_detected_pet(&mut self) {
        let Some(pet_id) = self.session.player.pet_object_id else {
            self.enriched_pet_object_id = None;
            return;
        };
        if self.enriched_pet_object_id == Some(pet_id) {
            return;
        }
        if let Some(status) = self.pet_object_buffer.get(&pet_id).cloned() {
            self.apply_pet_object(&status);
            self.enriched_pet_object_id = Some(pet_id);
        }
    }

    /// Apply a pet object's stats (identity + inventory) to the character cache
    /// and vault panel. Works for both the initial `Update` (which carries the
    /// freshly equipped pet's full identity + inventory) and later `NewTick`
    /// deltas. The Treasury and Vault > Materials views render from
    /// `account_data.characters`, so updates must land there; the vault panel
    /// keeps a separate API copy fed via `UpdateVaultPetSlot`.
    fn apply_pet_object(&mut self, status: &realmhound_core::protocol::data::ObjectStatusData) {
        let updates = extract_pet_inventory_updates(status);
        let identity = extract_pet_identity(status);
        let backpack_slots = extract_pet_backpack_slots(status);
        if updates.is_empty() && identity.is_empty() && backpack_slots.is_none() {
            return;
        }
        let Some(char_id) = self.session.player.char_id else {
            return;
        };
        let Some((pet_instance_id, seasonal)) = self.account_data.characters.pet_info(char_id)
        else {
            return;
        };
        let mut changed = false;
        // Enrich identity first so the character card can render the newly
        // equipped pet's sprite/name before an API refresh.
        if self.account_data.characters_mut().apply_pet_identity(
            pet_instance_id,
            seasonal,
            &identity,
        ) {
            changed = true;
        }
        if let Some(slots) = backpack_slots {
            if self.account_data.characters_mut().set_pet_inventory_slots(
                pet_instance_id,
                seasonal,
                slots,
            ) {
                tracing::debug!(
                    "[PET] Updated pet_instance_id={} (seasonal={}) inventory_slots={}",
                    pet_instance_id,
                    seasonal,
                    slots
                );
                changed = true;
            }
        }
        for u in &updates {
            if self
                .account_data
                .characters_mut()
                .update_pet_inventory_slot(
                    pet_instance_id,
                    seasonal,
                    u.slot,
                    u.item_id,
                    u.stack_count,
                )
            {
                changed = true;
            }
        }
        if changed {
            self.account_data.bump_generation();
            self.char_view_gen += 1;
            if !updates.is_empty() || backpack_slots.is_some() {
                self.inventory_gen += 1;
            }
        }
    }

    /// Dispatch a domain event: re-broadcast to the session-independent panels,
    /// then apply model-side effects and emit derived updates.
    /// Emit the Live Feed / sound side effects for a decoded area-unlock
    /// broadcast. Single pops surface immediately; monument activations are
    /// accumulated (last human popper wins) and surfaced together on Oryx's
    /// Sanctuary entry. Shared by the text and ServerMessage-notification paths.
    fn apply_area_unlock(&mut self, msg: AreaUnlockMsg) {
        match msg {
            AreaUnlockMsg::Single {
                item_name,
                title,
                kind,
                popper,
            } if !popper.is_empty() => {
                let show = self
                    .settings
                    .read()
                    .map(|s| s.live_feed.show_area_unlocks)
                    .unwrap_or(false);
                if show {
                    let item_id = realmhound_core::assets::get_asset_manager()
                        .object_id_for_name(item_name)
                        .unwrap_or(0);
                    // The panel assembles the message from the current template,
                    // so later edits apply to entries already in the feed.
                    let thanks = if self.is_local_player(&popper) {
                        Vec::new()
                    } else {
                        vec![(String::new(), popper.clone())]
                    };
                    self.record_live_event(LiveEventView::AreaUnlock {
                        title: title.to_string(),
                        kind,
                        contributions: vec![(item_id, popper.clone())],
                        thanks: thanks.clone(),
                    });
                    self.emit(WorkerAction::AreaUnlock {
                        title: title.to_string(),
                        kind,
                        contributions: vec![(item_id, popper)],
                        thanks,
                    });
                }
            }
            // Monument activation: remember the last human popper for this
            // monument. Surfaces later as a combined Oryx's Sanctuary entry.
            AreaUnlockMsg::Monument { index, popper } if !popper.is_empty() => {
                self.monument_poppers[index] = Some(popper);
            }
            _ => {}
        }
    }

    /// Runs multi-client account verification for an `Update` packet and applies
    /// all identity side effects (ignore the connection + reset session + clear
    /// buffered location + wipe party on mismatch; persist settings on first
    /// run; commit the display name only once confirmed as the main). Returns
    /// the verdict so callers can gate downstream processing. Shared by the
    /// gated (tentative-connection) path and the normal `UpdateReceived` arm.
    fn run_account_verification(
        &mut self,
        update: &realmhound_core::protocol::packets::UpdatePacket,
    ) -> AccountVerifyResult {
        let Some(player_id) = self.session.player.object_id else {
            return AccountVerifyResult::NoAction;
        };
        let Some(obj) = update.find_object(player_id) else {
            return AccountVerifyResult::NoAction;
        };
        let identity = extract_account_identity(&obj.status);
        if let Some(name) = identity.account_name.as_ref() {
            if self.session.connection.detected_account_name.as_deref() != Some(name.as_str()) {
                tracing::debug!("[ACCOUNT] Detected player name: {}", name);
            }
        }
        let verify = self.session.verify_account_identity(
            identity.account_id.as_deref(),
            identity.account_name.as_deref(),
        );
        match &verify {
            AccountVerifyResult::Mismatch {
                detected_id,
                saved_id,
            } => {
                tracing::warn!(
                    "[ACCOUNT] Account mismatch! detected={}, saved={}. Ignoring connection.",
                    realmhound_core::logging::mask_account_id(detected_id),
                    realmhound_core::logging::mask_account_id(saved_id)
                );
                if let Some(conn_key) = self.session.connection.main_connection.take() {
                    self.reassembler.ignore_connection(&conn_key);
                }
                self.session.on_account_mismatch();
                // A mule may have buffered events while tentative; drop them so
                // none can replay onto the main's UI.
                self.pending_events.clear();
                // Drop any token captured from this foreign candidate so it can
                // never be committed as the selected account's credential.
                self.pending_credential = None;
                // A rejected alt/mule may have tentatively populated the party
                // panel before its identity was known; wipe it so a mule's party
                // never lingers on the main's UI.
                self.clear_party();
            }
            AccountVerifyResult::Verified => {
                tracing::debug!("[ACCOUNT] Account verified");
                self.release_pending_credential();
            }
            AccountVerifyResult::FirstRun { account_id, .. } => {
                // The selected profile is the authoritative identity, so a
                // first-run capture never rebinds `settings.account`; it is
                // migration/compat input only. The session already carries the
                // selected id, so this branch is effectively unreachable at
                // runtime and simply logs.
                tracing::info!(
                    "[ACCOUNT] First-run verification for {}",
                    realmhound_core::logging::mask_account_id(account_id)
                );
                self.release_pending_credential();
            }
            AccountVerifyResult::NoAction => {}
        }
        verify
    }

    fn dispatch_event(&mut self, event: GameEvent) {
        self.dispatch_event_inner(event, false);
    }

    fn dispatch_event_inner(&mut self, event: GameEvent, skip_verify: bool) {
        // --- Multi-client isolation gate ---
        // Once a main account is known, a freshly-accepted connection is
        // tentative until its `Update` verifies it as that main. RotMG opens a
        // new socket per map change, so the real main re-enters this tentative
        // window on every area switch (and a mule is repeatedly re-accepted
        // tentatively too). While tentative we must not leak events to the UI or
        // model, but we still run account verification (to accept or reject the
        // connection) and buffer everything else. When the connection verifies
        // as the main we replay the whole buffer in order -- so none of the
        // main's own loot/combat/location/objects are lost -- then process the
        // verifying `Update`. If it turns out to be a mule, the buffer is
        // discarded and nothing ever reaches the UI.
        let gated = self.session.connection.saved_account_id.is_some()
            && !self.session.connection.is_account_verified();
        if gated {
            let verify = match &event {
                GameEvent::UpdateReceived(update, _) => Some(self.run_account_verification(update)),
                _ => None,
            };
            match verify {
                Some(AccountVerifyResult::Verified)
                | Some(AccountVerifyResult::FirstRun { .. }) => {
                    // Confirmed as the main: flush the buffer in arrival order
                    // through the (now ungated) dispatch, then process this
                    // verifying Update so its objects/loot/combat aren't lost.
                    let buffered = std::mem::take(&mut self.pending_events);
                    for ev in buffered {
                        self.dispatch_event_inner(ev, false);
                    }
                    self.dispatch_event_inner(event, true);
                }
                Some(AccountVerifyResult::Mismatch { .. }) => {
                    // Rejected mule: the helper already cleared the buffer.
                }
                _ => {
                    // A non-Update event, or an Update before the player is yet
                    // identifiable (NoAction): keep buffering until we know who
                    // this connection belongs to. If the buffer fills before the
                    // candidate identifies itself, discard the whole candidate
                    // (never a partial replay) and free the slot for a retry.
                    if self.pending_events.len() < PENDING_EVENT_CAP {
                        self.pending_events.push(event);
                    } else {
                        tracing::warn!(
                            "[ACCOUNT] Candidate buffer overflow; discarding unverified candidate."
                        );
                        self.discard_unverified_candidate();
                    }
                }
            }
            return;
        }

        // --- Phase 1: realm discovery ---
        #[cfg(test)]
        self.dispatched_events.push(event.clone());
        for update in self.realm_discovery.on_event(&event) {
            self.emit_realm_discovery(update);
        }

        // --- Phase 2: model-side orchestration ---
        match event {
            GameEvent::RealmScoreChanged { score } => {
                self.record_feed_event(FeedContextEvent::RealmScore(score));
            }
            GameEvent::PortalUsed { object_id } => {
                self.record_feed_event(FeedContextEvent::PortalUsed { object_id });
                // Anchor to the portal's spawn, matching the displayed callout.
                // Unknown spawn stays unknown: never pretend `now` is the anchor.
                self.portal_anchor = self.portal_spawns.get(&object_id).copied();
            }
            GameEvent::PartyJoinRequestResponse(_) => {
                self.evaluate_party_alerts(&event);
            }
            GameEvent::ReconnectReceived { .. } => {}

            GameEvent::QuestsReceived(ref response) => {
                self.quests = Some(response.clone());
                self.pending_redeem_quest_id = None;
                self.quest_rev = self.quest_rev.wrapping_add(1);
            }
            GameEvent::QuestRedeemAttempted { ref quest_id } => {
                self.pending_redeem_quest_id = Some(quest_id.clone());
            }
            GameEvent::QuestRedeemResult { ok } => {
                if ok {
                    if let Some(quest_id) = self.pending_redeem_quest_id.take() {
                        if let Some(quest) = self
                            .quests
                            .as_mut()
                            .and_then(|packet| packet.quests.iter_mut().find(|q| q.id == quest_id))
                        {
                            quest.completed = true;
                            self.quest_rev = self.quest_rev.wrapping_add(1);
                        }
                    }
                }
            }

            GameEvent::ActivePetChanged { instance_id } => {
                self.apply_active_pet(instance_id);
            }
            GameEvent::PartyMemberJoined(ref member) => {
                self.add_party_member(member.player_id, &member.name);
                self.evaluate_party_alerts(&event);
            }
            GameEvent::PartyActionReceived {
                player_id,
                action_id,
            } => {
                // action 2 = Kicked, 6 = LeftParty
                if action_id == 2 || action_id == 6 {
                    self.remove_party_member_by_id(player_id);
                    self.party_alert_tracker.on_member_left_by_id(player_id);
                }
            }
            GameEvent::PartyListReceived(ref party_info) => {
                self.set_party_members(party_info);
                let local_name = self.session.connection.detected_account_name.clone();
                let leader_name = party_info
                    .party_players
                    .iter()
                    .find(|p| p.id == party_info.leader_id)
                    .map(|p| p.name.as_str());
                let is_leader = match (local_name.as_deref(), leader_name) {
                    (Some(me), Some(leader)) => me.eq_ignore_ascii_case(leader),
                    _ => false,
                };
                self.party.is_local_leader = is_leader;
                self.party.local_player_name = local_name.clone();
                self.bump_party();
                self.evaluate_party_alerts(&event);
            }

            // Character cache events (previously handled by CharactersPanel).
            GameEvent::CharacterDied {
                char_id,
                ref killed_by,
                total_fame,
                gravestone_type,
            } => {
                self.account_data.characters_mut().mark_dead(
                    char_id,
                    killed_by,
                    total_fame,
                    Some(gravestone_type),
                );
                // Feed the local death to combat so the finalizing fight can mark
                // the local participant as dead with the right gravestone sprite.
                self.combat
                    .on_local_death(char_id, gravestone_type, now_ms());
                if self.live_char_id == Some(char_id) {
                    self.live_char_id = None;
                    self.live_stat_raw.clear();
                }
                self.account_data.mark_dirty();
                self.char_view_gen += 1;
                self.inventory_gen += 1;
            }
            GameEvent::CharacterXmlReceived { ref xml } => {
                // Only ingest the account character list once the connection is
                // confirmed to be the saved main account, so mule/alt accounts
                // never populate the character pages.
                if self.session.connection.is_account_verified() {
                    match realmhound_core::api::parse_char_list(xml) {
                        Ok(characters) => {
                            tracing::debug!(
                                "[CHARACTERS] Parsed {} characters from packet",
                                characters.len()
                            );
                            for character in &characters {
                                self.account_data
                                    .characters_mut()
                                    .update_single_character(character);
                            }
                            self.account_data.mark_dirty();
                            self.char_view_gen += 1;
                            self.inventory_gen += 1;
                        }
                        Err(e) => {
                            tracing::error!("[CHARACTERS] Failed to parse character XML: {}", e);
                        }
                    }
                }
            }
            GameEvent::SeasonalStatusReceived {
                char_id,
                is_seasonal,
            } => {
                self.record_feed_event(FeedContextEvent::Seasonal(is_seasonal));
                self.account_data
                    .characters_mut()
                    .update_seasonal_status(char_id, is_seasonal);
                self.account_data.mark_dirty();
                self.char_view_gen += 1;
                self.inventory_gen += 1;
            }
            GameEvent::CrucibleStatusReceived { char_id, is_active } => {
                self.account_data
                    .characters_mut()
                    .update_crucible_status(char_id, is_active);
                self.push_local_snapshot();
                self.sync_shot_damage_bonus();
                self.account_data.mark_dirty();
                self.char_view_gen += 1;
            }
            GameEvent::AccountAcceleratorActivated { object_type } => {
                let now_unix = chrono::Utc::now().timestamp();
                if self
                    .account_data
                    .characters_mut()
                    .activate_estimated_accelerator(object_type, now_unix)
                {
                    self.account_data.mark_dirty();
                    self.char_view_gen += 1;
                }
            }
            GameEvent::CrucibleDefinitionsReceived(ref defs) => {
                if self
                    .account_data
                    .characters_mut()
                    .set_crucible_defs(defs.clone())
                {
                    self.sync_shot_damage_bonus();
                    self.account_data.mark_dirty();
                    self.char_view_gen += 1;
                }
            }
            GameEvent::BloodRitualDefinitionsReceived(ref defs) => {
                if self
                    .account_data
                    .characters_mut()
                    .replace_blood_ritual_defs(defs.clone())
                {
                    self.sync_shot_damage_bonus();
                    self.account_data.mark_dirty();
                    self.char_view_gen += 1;
                }
            }
            GameEvent::ExaltationUpdated {
                class_type,
                ref exaltation,
            } => {
                // Gated on a verified main account so a mule/alt loading an
                // unexalted character into nexus can't overwrite the main's
                // exaltation progress.
                if self.session.connection.is_account_verified() {
                    let has_baseline = !self.account_data.characters.exaltation_stats.is_empty();
                    let previous = self
                        .account_data
                        .characters
                        .exaltation_stats
                        .get(&class_type)
                        .cloned();
                    let changed = previous
                        .as_ref()
                        .map(|existing| existing != exaltation)
                        .unwrap_or(true);
                    if changed {
                        if has_baseline {
                            let baseline = previous.unwrap_or_default();
                            for change in baseline.diff_capped_gains(exaltation) {
                                self.record_live_event(LiveEventView::Exaltation {
                                    class_type,
                                    stat: change.stat,
                                    current: change.current,
                                    delta: change.delta,
                                    is_milestone: change.is_milestone(),
                                });
                            }
                        }
                        self.account_data
                            .characters_mut()
                            .exaltation_stats
                            .insert(class_type, exaltation.clone());
                        self.sync_shot_damage_bonus();
                        self.account_data.mark_dirty();
                        self.char_view_gen += 1;
                    }
                }
            }

            // Dust updates: persist to account data (bumps generation + saves).
            GameEvent::DustUpdated {
                ref amounts,
                is_seasonal,
            } => {
                self.account_data.update_dust(amounts.clone(), is_seasonal);
                self.record_feed_event(FeedContextEvent::DustUpdated {
                    amounts: amounts.clone(),
                    is_seasonal,
                });
                let previous = self.dust_state.get(is_seasonal).cloned();
                self.dust_state.update(amounts.clone(), is_seasonal);
                if let Some(previous) = previous {
                    let previously_full = previous.full_types();
                    for dust_type in amounts.full_types() {
                        if !previously_full.contains(&dust_type) {
                            self.record_live_event(LiveEventView::DustFull {
                                is_seasonal,
                                dust_type,
                            });
                        }
                    }
                }
            }

            // Account-level Widget Bar stats (stars, fame, gold, forge fire, materials).
            GameEvent::AccountStatsUpdated(ref update) => {
                self.account_data.update_account_stats(update);
            }

            GameEvent::EntityHit { target_id } => {
                self.loot_tracker.on_entity_hit(target_id);
            }
            GameEvent::LocalPlayerHit {
                target_id,
                bullet_id,
                shooter_id,
                main_id,
            } => {
                self.combat
                    .on_local_hit(target_id, bullet_id, shooter_id, main_id, now_ms());
            }
            GameEvent::LocalPlayerShot {
                bullet_id,
                weapon_id,
                projectile_id,
                client_time,
                shot_x,
                shot_y,
                angle,
            } => {
                self.combat.on_local_shot(
                    weapon_id,
                    projectile_id,
                    bullet_id,
                    client_time,
                    shot_x,
                    shot_y,
                    angle,
                    now_ms(),
                );
            }
            GameEvent::AllyOrSummonShot {
                owner_id,
                summoner_id,
                bullet_id,
                bullet_count,
                damage,
                container_type,
                bullet_type,
            } => {
                self.combat.on_ally_shot(
                    owner_id,
                    summoner_id,
                    bullet_id,
                    bullet_count,
                    damage,
                    container_type,
                    bullet_type,
                );
            }
            GameEvent::EnemyShot {
                owner_id,
                bullet_id,
                bullet_type,
                damage,
                num_shots,
            } => {
                self.combat
                    .on_enemy_shot(owner_id, bullet_id, bullet_type, damage, num_shots);
            }
            GameEvent::LocalPlayerWasHit {
                bullet_id,
                enemy_id,
            } => {
                self.combat.on_player_hit(bullet_id, enemy_id, now_ms());
            }
            GameEvent::LocalItemUsed {
                item_id,
                x,
                y,
                use_item_flag,
            } => {
                self.combat
                    .on_use_item(item_id, x, y, use_item_flag, now_ms());
            }
            GameEvent::DamageDealt {
                target_id,
                attacker_id,
                amount,
            } => {
                self.combat
                    .on_damage(target_id, attacker_id, amount as i64, now_ms());
            }
            GameEvent::PlayerLoaded {
                char_id,
                object_id,
                ref new_character,
                ref pc_stats,
            } => {
                // If brand-new character, add to the character cache. Gated on a
                // verified main account so a mule/alt character loading into
                // nexus is not added to the character pages.
                if let Some(ref pending) = new_character {
                    if self.session.connection.is_account_verified() {
                        self.account_data.characters_mut().add_new_character(
                            char_id,
                            pending.class_id,
                            pending.skin_id as i32,
                            pending.is_seasonal,
                        );
                        self.account_data.mark_dirty();
                        self.char_view_gen += 1;
                        self.inventory_gen += 1;
                    }
                }

                // Notify loot tracker
                self.loot_tracker.on_create_success(char_id, object_id);
                self.combat.on_player_loaded(object_id, char_id);

                // Mark as live character
                self.live_char_id = Some(char_id);
                self.live_blood_ritual_observed.clear();
                // The combat engine reads the mastery/seasonal shot multipliers
                // from the character data, so it needs them for this character.
                self.sync_shot_damage_bonus();
                // Fresh character: drop any prior character's accumulated stats so
                // base = stat - boost is derived from this character's snapshot.
                self.live_stat_raw.clear();
                self.account_data.characters_mut().mark_live(char_id);
                self.char_view_gen += 1;

                // Seed active_pet_instance_id from the character cache when
                // ActivePetUpdate hasn't been sent on map entry.
                if self.session.player.active_pet_instance_id.is_none() {
                    if let Some((pet_instance_id, _seasonal)) =
                        self.account_data.characters.pet_info(char_id)
                    {
                        self.session.player.active_pet_instance_id = Some(pet_instance_id);
                    }
                }

                // Update PCStats
                if !pc_stats.is_empty() {
                    if self
                        .account_data
                        .characters_mut()
                        .apply_pc_stats(char_id, pc_stats)
                    {
                        tracing::debug!(
                            "[CHARACTERS] Updated PCStats for char_id={} (len={})",
                            char_id,
                            pc_stats.len()
                        );
                        self.account_data.mark_dirty();
                        self.char_view_gen += 1;
                    }
                }
            }
            GameEvent::MapChanged {
                ref display_name,
                ref realm_name,
                fp,
                is_dungeon,
                current_realm_score,
                max_realm_score,
                ref dungeon_modifiers,
                ref dungeon_grade,
                ..
            } => {
                // The UI must see the same transition context the worker saw,
                // even if it paints much later.
                let previous_origin = (is_dungeon && self.last_learned_fp == Some(fp))
                    .then(|| self.feed.current.dungeon_origin.clone())
                    .flatten();
                self.record_feed_event(FeedContextEvent::Location {
                    display_name: display_name.clone(),
                    realm_name: realm_name.clone(),
                    current_realm_score,
                    max_realm_score,
                    is_dungeon,
                });
                if let Some(origin) = previous_origin {
                    self.feed.current.dungeon_origin = Some(origin);
                }
                if let Some(origin) = &mut self.feed.current.dungeon_origin {
                    origin.map_seed = fp;
                }
                let origin = self.feed.current.dungeon_origin.clone();
                self.emit(WorkerAction::DungeonCallout {
                    display_name: display_name.clone(),
                    modifiers: dungeon_modifiers.clone(),
                    grade: dungeon_grade.clone(),
                    origin: origin.clone(),
                });
                // Reset per-map ephemeral state (encounters, portals, pet buffer,
                // and non-party appearance cache).
                self.reset_map_state();
                if !is_dungeon {
                    // Same ordered window as the entry, so a dungeon entered and
                    // left between paints cannot reappear as joinable.
                    self.record_live_event(LiveEventView::DungeonLeft);
                    self.portal_anchor = None;
                    self.last_learned_fp = None;
                }
                self.in_dungeon = is_dungeon;
                if is_dungeon {
                    let key = crate::panels::live_feed::format_dungeon_name(display_name);
                    // Repeated MapInfo for the same instance must not count as a
                    // new run for learned event modifiers.
                    if self.last_learned_fp != Some(fp) {
                        self.last_learned_fp = Some(fp);
                        self.remember_dungeon_mods(&key, dungeon_modifiers);
                    }
                    self.record_live_event(LiveEventView::Dungeon {
                        fp,
                        display_name: display_name.clone(),
                        modifiers: dungeon_modifiers.clone(),
                        grade: dungeon_grade.clone(),
                        origin: origin.unwrap_or_default(),
                    });
                }
                // Remaining: notify loot tracker of new map.
                self.loot_tracker.on_map_info(display_name, fp);
                self.combat
                    .on_map_change(display_name, fp, now_ms(), dungeon_modifiers);

                // Lost Halls Rune monuments: surface a single combined entry when
                // the player enters Oryx's Sanctuary, listing only the monuments a
                // real player activated (auto-activations are silent). Clear the
                // tracker on Sanctuary entry and whenever leaving Lost Halls so a
                // failed/other run never leaks stale poppers.
                let map = display_name.trim();
                if map == "Oryx's Sanctuary" {
                    self.flush_monument_entry();
                    self.monument_poppers = [None, None, None];
                } else if map != "Lost Halls" {
                    self.monument_poppers = [None, None, None];
                }

                // Track realm entry so join-time taunt replays can be suppressed.
                // Realms report a realm score; nexus/dungeons do not.
                let now = std::time::Instant::now();
                self.map_entered_at = Some(now);
                self.realm_entered_at = if max_realm_score > 0 { Some(now) } else { None };

                // New realm/map: reset the Keyper tower-wave latch only when
                // this is a *different* realm than the one the latch applies to.
                // Leaving to a dungeon/nexus (max_realm_score == 0) keeps both
                // the latch and its realm, so returning to the same realm with a
                // still-active tower wave doesn't re-notify.
                if max_realm_score > 0 {
                    let realm = Some(realm_name.clone());
                    if self.keyper_realm != realm {
                        self.keyper_realm = realm;
                        self.keyper_towers_announced = false;
                    }
                }
                // Mirror the Live Feed's realm key ("NexusPortal.Mesa" -> "Mesa")
                // so worker-side alert dedup matches the visible entry scope.
                self.current_realm = realm_name
                    .split_once('.')
                    .map(|(_, realm)| realm.to_string());

                // Optional alerts: play a dedicated sound once when entering a
                // dungeon whose modifier set drives a special callout outline.
                // Golden (Dimitus) and Red (dangerous) outlines
                // each get their own sound. Repeated MapInfo packets are deduped.
                if Self::update_dungeon_alert(
                    &mut self.last_dungeon_alert,
                    is_dungeon,
                    fp,
                    display_name,
                    dungeon_modifiers,
                    dungeon_grade,
                ) {
                    use realmhound_core::dungeon_modifiers::{outline_kind, OutlineKind};
                    let (dimitus, bad_mod) = self
                        .settings
                        .read()
                        .map(|s| (s.sound.dimitus_dungeon, s.sound.bad_mod_warning))
                        .unwrap_or((false, false));
                    match outline_kind(dungeon_modifiers) {
                        OutlineKind::Golden if dimitus => {
                            self.emit(WorkerAction::Audio(AudioCommand::Play(
                                SoundType::DimitusAlert,
                            )));
                        }
                        OutlineKind::Red if bad_mod => {
                            self.emit(WorkerAction::Audio(AudioCommand::Play(
                                SoundType::BadModWarning,
                            )));
                        }
                        _ => {}
                    }
                }
            }
            GameEvent::VaultContentReceived {
                ref packet,
                vault_type,
            } => {
                // Update the canonical account vault (single source of truth).
                self.account_data
                    .update_vault_from_packet(packet, vault_type);
                // Drives vault + Treasury live-vault resync.
                self.vault_view_gen += 1;
                self.inventory_gen += 1;
            }
            GameEvent::ForgeUnlockedBlueprints {
                seasonal_forge,
                ref item_ids,
            } => {
                // The list is authoritative for its forge: entering the Nexus
                // re-sends it, including entries earned since the last one.
                if seasonal_forge == 0 {
                    self.account_data.unlocked_blueprints_regular =
                        std::sync::Arc::new(item_ids.clone());
                } else {
                    self.account_data.unlocked_blueprints_seasonal =
                        std::sync::Arc::new(item_ids.clone());
                }
                self.account_data.bump_generation();
                self.unlocks_gen += 1;
            }
            GameEvent::ObjectUnlocked { unlock_id, .. } => {
                // Live unlock notifications only add ids (unlocks are permanent);
                // this is what gives pet skins an OWNED tag, since char/list has
                // no pet-skin list.
                if unlock_id > 0 && !self.account_data.owned_wardrobe_ids.contains(&unlock_id) {
                    self.account_data.owned_wardrobe_ids_mut().push(unlock_id);
                    self.account_data.bump_generation();
                    self.unlocks_gen += 1;
                }
            }
            GameEvent::PetStoneUsed { item_type } => {
                // The stone that was just applied unlocks its target pet skin; no
                // list or notification reports that, so record the skin itself.
                let skin =
                    realmhound_core::assets::get_asset_manager().pet_skin_unlocked_id(item_type);
                if let Some(skin) = skin.filter(|s| *s > 0) {
                    if !self.account_data.owned_wardrobe_ids.contains(&skin) {
                        self.account_data.owned_wardrobe_ids_mut().push(skin);
                        self.account_data.bump_generation();
                        self.unlocks_gen += 1;
                    }
                }
            }
            GameEvent::PlayerDeathAnnounced {
                ref message,
                picture_type,
            } => {
                // The authoritative remote-death signal: a PlayerDeath
                // notification carries the `s.death` payload (victim + killer) and
                // picture_type is the exact gravestone object type.
                if let Some((victim, killer)) = parse_remote_death("", message) {
                    tracing::debug!(
                        "[COMBAT] Remote death notification: player='{}' killed_by='{}' grave_type={}",
                        victim,
                        killer,
                        picture_type
                    );
                    self.combat
                        .on_remote_death(&victim, &killer, picture_type, now_ms());
                } else {
                    tracing::warn!(
                        "[COMBAT] Undecoded PlayerDeath notification: message='{}' picture_type={}",
                        message,
                        picture_type
                    );
                }
            }
            GameEvent::TextReceived(ref text) => {
                if let Some((server, realm)) =
                    crate::panels::live_feed::parse_server_command_packet(text)
                {
                    self.record_feed_event(FeedContextEvent::ServerCommand { server, realm });
                }
                let is_crystal =
                    text.recipient.is_empty() && text.name.contains("Mysterious Crystal");
                if is_crystal {
                    if let Some(update) = self.realm_discovery.crystal_message(text.object_id) {
                        self.emit_realm_discovery(update);
                    }
                }
                // Detect realm-close / lag-warning before from_text_packet filters them out.
                if text.name.contains("Oryx the Mad God") {
                    let raw = &text.text;
                    if raw.contains("s.oryx_closed_realm") {
                        self.record_live_event(LiveEventView::Warning {
                            text: "Realm closed!".to_string(),
                            severity: crate::panels::live_feed::WarningSeverity::Orange,
                            copyable: false,
                        });
                        self.record_feed_event(FeedContextEvent::RealmClosed);
                        self.realm_close_pending = true;
                    } else if raw.contains("s.oryx_minions_failed") {
                        if self.in_dungeon {
                            self.record_live_event(LiveEventView::Warning {
                                text: "Oryx lag incoming, careful!".to_string(),
                                severity: crate::panels::live_feed::WarningSeverity::Red,
                                copyable: true,
                            });
                        }
                    }
                }

                // Special "area unlock" broadcasts (Wine Cellar Incantation, Lost
                // Halls Rune monuments, Vial of Pure Darkness). Kept as a fallback
                // for any that arrive as plain text; the primary carrier is the
                // ServerMessage notification path (`AreaUnlockBroadcast`).
                if let Some(msg) = parse_area_unlock(&text.text) {
                    self.apply_area_unlock(msg);
                }

                // Legacy text death announcement. The live server sends the
                // authoritative signal as a PlayerDeath notification, but accept
                // the rendered/stringlist form here too.
                if let Some((victim, killer)) = parse_remote_death(&text.name, &text.text) {
                    tracing::debug!(
                        "[COMBAT] Remote death broadcast: player='{}' killed_by='{}'",
                        victim,
                        killer
                    );
                    self.combat.on_remote_death(&victim, &killer, 0, now_ms());
                } else if text.text.contains("\"s.death\"") {
                    // A death broadcast we could not decode: record the raw shape
                    // so a payload change can be spotted instead of silently
                    // dropping the authoritative death signal.
                    tracing::warn!(
                        "[COMBAT] Undecoded death broadcast: name='{}' text='{}'",
                        text.name,
                        text.text
                    );
                }

                // Boss taunts drive the Marble Colossus survival-phase split off
                // its authoritative second-coming taunt, Moonlight Village's
                // completion and Spectral Penitentiary's hard mode off its
                // mini-bosses' objective-cleared lines (the object id ties the
                // taunt to the boss's fight where needed).
                self.combat.on_boss_text(
                    text.object_id,
                    Some(text.name.as_str()),
                    &text.text,
                    now_ms(),
                );

                // Keyper seasonal event: the realm-wide "#The Keyper" taunts are
                // the authoritative spawn/tower cues. Suppress join-time replays
                // like ordinary boss calls.
                if let Some(cue) =
                    realmhound_core::keyper::classify_keyper_taunt(&text.name, &text.text)
                {
                    let in_join_settle = self
                        .realm_entered_at
                        .map(|t| t.elapsed() < REALM_JOIN_SETTLE)
                        .unwrap_or(false);
                    tracing::info!(
                        "[BOSS_CALL] keyper packet: cue={:?} in_join_settle={} server={:?} realm={:?} packet_name={:?} packet_object_id={} recipient={:?} num_stars={} bubble_time={} is_supporter={} star_background={} text={:?} clean_text={:?}",
                        cue,
                        in_join_settle,
                        self.feed.current.server_name,
                        self.feed.current.realm_name,
                        text.name,
                        text.object_id,
                        text.recipient,
                        text.num_stars,
                        text.bubble_time,
                        text.is_supporter,
                        text.star_background,
                        text.text,
                        text.clean_text
                    );
                    if !in_join_settle {
                        self.on_keyper_cue(cue);
                    }
                }

                // Fallback carrier for a dungeon ping if it arrives as a text
                // message rather than a PlayerCallout notification. Require the
                // localization key so ordinary typed chat cannot fire the alert.
                if text.text.to_ascii_lowercase().contains("dungeon.drop") {
                    if let Some(dungeon) =
                        crate::dungeon_sound::dungeon_from_ping_message(&text.text)
                    {
                        self.play_dungeon_sound(
                            dungeon,
                            realmhound_core::settings::DungeonTriggerKind::Ping,
                        );
                    }
                }

                if let Some(names) = crate::panels::live_feed::parse_who_roster(&text.text) {
                    self.record_live_event(LiveEventView::WhoRoster { names });
                }

                // Chat message + boss call (resolved here using our own session).
                if let Some(mut chat_msg) = ChatMessage::from_text_packet(text) {
                    if let Some(boss_id) = chat_msg.boss_id {
                        // Drop join-time state replays: when the server syncs us
                        // into a realm it re-broadcasts taunts for events already
                        // alive. The official client hides these, so suppress boss
                        // calls that land within the settle window of realm entry.
                        let in_join_settle = self
                            .realm_entered_at
                            .map(|t| t.elapsed() < REALM_JOIN_SETTLE)
                            .unwrap_or(false);
                        tracing::info!(
                            "[BOSS_CALL] text packet: boss_id={} resolved_name={:?} in_join_settle={} is_crystal={} server={:?} realm={:?} packet_name={:?} packet_object_id={} recipient={:?} num_stars={} bubble_time={} is_supporter={} star_background={} text={:?} clean_text={:?}",
                            boss_id,
                            chat_msg.text,
                            in_join_settle,
                            is_crystal,
                            self.feed.current.server_name,
                            self.feed.current.realm_name,
                            text.name,
                            text.object_id,
                            text.recipient,
                            text.num_stars,
                            text.bubble_time,
                            text.is_supporter,
                            text.star_background,
                            text.text,
                            text.clean_text
                        );
                        if !in_join_settle && !is_crystal {
                            if self.should_play_boss_call(boss_id, &chat_msg.text) {
                                self.play_realm_event_sound(boss_id, &chat_msg.text, None);
                            }
                            self.record_live_event(LiveEventView::BossCall {
                                boss_id,
                                name: chat_msg.text.clone(),
                                server_name: self.feed.current.server_name.clone(),
                                realm_name: self.feed.current.realm_name.clone(),
                            });
                        }
                    } else {
                        // Owned so the pings below do not hold a borrow of `self`
                        // across the audio emits.
                        let me = self.session.connection.detected_account_name.clone();
                        let is_self = me
                            .as_deref()
                            .map(|m| chat_msg.sender.eq_ignore_ascii_case(m))
                            .unwrap_or(false);
                        if chat_msg.chat_type == ChatType::Whisper && is_self {
                            chat_msg.is_outgoing = true;
                        }
                        // Social notification sounds (RealmShark parity): ping on
                        // inbound whisper / party / guild messages, never on our
                        // own. Each is gated by its per-sound toggle.
                        if !is_self {
                            let social = match chat_msg.chat_type {
                                ChatType::Whisper => Some(SoundType::Pm),
                                ChatType::Party => Some(SoundType::Party),
                                ChatType::Guild => Some(SoundType::Guild),
                                _ => None,
                            };
                            if let Some(sound) = social {
                                let enabled = self
                                    .settings
                                    .read()
                                    .map(|s| sound.is_enabled(&s.sound))
                                    .unwrap_or(false);
                                if enabled {
                                    self.emit(WorkerAction::Audio(AudioCommand::Play(sound)));
                                }
                            }

                            // Opt-in extras: ping when the body of a player chat
                            // message mentions our character name, or when it
                            // contains the trigger word the user configured. Only
                            // the body is searched, so authoring the message or
                            // being the whisper recipient never triggers them by
                            // itself. Server announcements and boss calls are not
                            // chat traffic and never ping.
                            if matches!(
                                chat_msg.chat_type,
                                ChatType::Normal
                                    | ChatType::Party
                                    | ChatType::Guild
                                    | ChatType::Whisper
                            ) {
                                // Normalize the body once and reuse it for every
                                // configured alert instead of per variant.
                                let normalized_body =
                                    realmhound_core::chat_ping::NormalizedChatBody::new(
                                        &chat_msg.text,
                                    );
                                let (mention_ping, custom_pings) = self
                                    .settings
                                    .read()
                                    .map(|s| {
                                        let pings = normalized_body.pings_for(
                                            &chat_msg.text,
                                            me.as_deref(),
                                            "",
                                        );
                                        let custom = if SoundType::CustomChat.is_enabled(&s.sound) {
                                            s.sound
                                                .custom_chat_alerts
                                                .iter()
                                                .filter(|alert| {
                                                    normalized_body
                                                        .matches_any_trigger(&alert.words)
                                                })
                                                .map(|alert| {
                                                    let key = alert.sound_key();
                                                    let volume = s.sound.sound_volume(&key);
                                                    (key, volume)
                                                })
                                                .collect::<Vec<_>>()
                                        } else {
                                            Vec::new()
                                        };
                                        (
                                            pings.ign_mention
                                                && SoundType::IgnMention.is_enabled(&s.sound),
                                            custom,
                                        )
                                    })
                                    .unwrap_or((false, Vec::new()));
                                if mention_ping {
                                    self.emit(WorkerAction::Audio(AudioCommand::Play(
                                        SoundType::IgnMention,
                                    )));
                                }
                                for (custom_key, volume) in custom_pings {
                                    self.emit(WorkerAction::Audio(AudioCommand::PlayCustomChat {
                                        custom_key,
                                        volume,
                                    }));
                                }
                            }
                        }
                        if chat_msg.chat_type == ChatType::Whisper && !chat_msg.is_outgoing {
                            self.record_live_event(LiveEventView::Dm {
                                sender: chat_msg.sender.clone(),
                                text: chat_msg.text.clone(),
                            });
                        }
                        self.emit(WorkerAction::ChatLog(chat_msg));
                    }
                }

                // Party leave messages.
                if let Some(player_name) = text.text.strip_suffix(" has left the party") {
                    self.remove_party_member_by_name(player_name);
                }

                // Notify loot tracker (for delayed drop triggers).
                self.loot_tracker.on_text_packet(&text.name, &text.text);
            }
            GameEvent::PlayerCallout {
                ref message,
                sender_object_id,
                ..
            } => {
                if self.session.player.object_id != Some(sender_object_id) {
                    if let Some(dungeon) = crate::dungeon_sound::dungeon_from_ping_message(message)
                    {
                        self.play_dungeon_sound(
                            dungeon,
                            realmhound_core::settings::DungeonTriggerKind::Ping,
                        );
                    }
                }
            }
            GameEvent::PortalOpened {
                ref message,
                picture_type,
            } => {
                // Key-pop: the PortalOpened notification carries the opener's
                // name in a `"player":"<name>"` field. Realm/other portal opens
                // omit it, so its presence identifies a genuine key pop.
                if let Some(raw) = extract_json_string_field(message, "player") {
                    let opener = raw.split(',').next().unwrap_or("").trim().to_string();
                    if !opener.is_empty() {
                        let raw_name = realmhound_core::assets::get_asset_manager()
                            .object_name(picture_type)
                            .unwrap_or_default();
                        // The difficulty filter buckets the dungeon by its grave
                        // rating; unknown dungeons pass through.
                        let tier = realmhound_core::assets::key_pop_tier(&raw_name);
                        // Portal object names carry a trailing " Portal"; drop it
                        // for a clean Live Feed label.
                        let dungeon_name = raw_name
                            .strip_suffix(" Portal")
                            .unwrap_or(&raw_name)
                            .to_string();
                        let (play, show) = self
                            .settings
                            .read()
                            .map(|s| {
                                let sound_allowed = s.sound.keypop_tiers.allows(tier);
                                let feed_allowed = s.live_feed.key_pop_tiers.allows(tier);
                                (
                                    s.sound.keypop && sound_allowed,
                                    s.live_feed.show_key_pops && feed_allowed,
                                )
                            })
                            .unwrap_or((false, false));
                        if play {
                            self.emit(WorkerAction::Audio(AudioCommand::Play(
                                SoundType::key_pop_for_tier(tier),
                            )));
                        }
                        if show {
                            let mgr = realmhound_core::assets::get_asset_manager();
                            let key_id = mgr
                                .key_id_for_dungeon(&dungeon_name)
                                .unwrap_or(picture_type);
                            let thankable = !self.is_local_player(&opener);
                            self.record_live_event(LiveEventView::KeyPop {
                                opener,
                                key_id,
                                dungeon_name,
                                thankable,
                            });
                        }
                    }
                }
            }
            GameEvent::AreaUnlockBroadcast { ref message } => {
                if let Some(msg) = parse_area_unlock_json(message) {
                    self.apply_area_unlock(msg);
                }
            }
            GameEvent::TradeRequested { .. } => {
                let play = self.settings.read().map(|s| s.sound.trade).unwrap_or(false);
                if play {
                    self.emit(WorkerAction::Audio(AudioCommand::Play(SoundType::Trade)));
                }
            }
            GameEvent::UpdateReceived(ref update, time_ms) => {
                self.observe_party_appearance(update);
                // Player stats + loot tracker
                if let Some(player_id) = self.session.player.object_id {
                    if let Some(obj) = update.find_object(player_id) {
                        // Ensure character exists in cache (for characters not created this session)
                        if let Some(char_id) = self.session.player.char_id {
                            // Only mutate/dirty when the character is genuinely new;
                            // matches the original behavior where add_new_character was a
                            // no-op for existing characters (no dirty/resync). Gated on a
                            // verified main account so mule/alt characters entering nexus
                            // are never added to the character pages.
                            if self.session.connection.is_account_verified()
                                && self
                                    .account_data
                                    .characters
                                    .find_character(char_id)
                                    .is_none()
                            {
                                let is_seasonal = obj.is_seasonal().unwrap_or(false);
                                let class_id = obj.object_type;
                                self.account_data.characters_mut().add_new_character(
                                    char_id,
                                    class_id,
                                    0, // skin will be updated from NewTick
                                    is_seasonal,
                                );
                                self.account_data.mark_dirty();
                                self.char_view_gen += 1;
                                self.inventory_gen += 1;
                            }
                        }

                        self.loot_tracker
                            .on_player_object_type(obj.object_type as i32);
                        self.loot_tracker
                            .on_player_stats(player_id, &obj.status, time_ms);
                        // Spawn snapshot carries all base stats + boosts: seed the
                        // live stats accumulator so the cache's maxed count and
                        // derived stats are correct immediately, not only after an
                        // API refresh.
                        self.merge_live_stats(&obj.status);

                        // Multi-client isolation: verify account identity. Skip when
                        // the gated pass already verified this exact Update packet.
                        let account_mismatch = if skip_verify {
                            false
                        } else {
                            matches!(
                                self.run_account_verification(update),
                                AccountVerifyResult::Mismatch { .. }
                            )
                        };

                        // The Update packet carries the player's full status, so it
                        // is the reliable source for the current skin/dyes when a
                        // character was skinned before capture started.
                        // Skipped on account mismatch so a rejected alt connection
                        // never overwrites the main character's appearance.
                        if !account_mismatch {
                            if let Some(char_id) = self.session.player.char_id {
                                let appearance = parse_player_appearance(&obj.status);
                                if self.account_data.characters_mut().apply_appearance(
                                    char_id,
                                    appearance.skin,
                                    appearance.tex1,
                                    appearance.tex2,
                                ) {
                                    self.account_data.mark_dirty();
                                    self.char_view_gen += 1;
                                    self.inventory_gen += 1;
                                }
                            }
                        }
                    }
                }

                // Process new objects for loot tracking + encounters
                for obj in &update.new_objects {
                    self.loot_tracker.on_object_spawn(
                        obj.object_id(),
                        obj.object_type as i32,
                        &obj.status,
                        time_ms,
                    );
                    self.combat.on_object_spawn(
                        obj.object_id(),
                        obj.object_type as i32,
                        &obj.status,
                        time_ms as i64,
                    );

                    // A spawn carries the character's full stat set, so this is where a login
                    // reports a Blood Ritual tier that was set earlier in Nexus (stat 155's
                    // string value is the definition id; empty means none).
                    if Some(obj.object_id()) == self.session.player.object_id {
                        for stat in &obj.status.stats {
                            if stat.stat_type_id == 155 {
                                let id = stat.string_stat_value.as_deref().unwrap_or("");
                                self.apply_blood_ritual_stat(id, true, time_ms as i64);
                            }
                        }
                    }
                }

                // A pet's full inventory + identity ride only in its spawn
                // `Update`; later NewTicks are position-only. Detection can
                // latch a tick after the spawn (the ActivePetUpdate mapping or
                // the map-load proximity latch), so buffer every known pet's
                // spawn status, reconcile the active pet, then replay the
                // detected pet's buffered status so its inventory lands.
                for obj in &update.new_objects {
                    if self
                        .session
                        .player
                        .known_pet_object_ids
                        .contains(&obj.object_id())
                    {
                        self.pet_object_buffer
                            .insert(obj.object_id(), obj.status.clone());
                    }
                }
                if let Some(active_pet_id) = self.session.player.active_pet_instance_id {
                    self.apply_active_pet(active_pet_id);
                }
                self.enrich_detected_pet();

                // Portal spawn times anchor the callout countdowns, and newly
                // seen dungeon portals in the player's FOV can trigger the
                // Dungeons "Portal" notification. `portal_spawns` is cleared on
                // map change, so each portal object notifies once per map.
                // Suppress the initial object burst from map load and hub maps
                // (Nexus/Bazaar/Guild Hall) so entering a busy hub is silent.
                let portal_alerts_armed = portal_sound_armed(
                    self.feed.current.map_is_hub,
                    self.map_entered_at,
                    std::time::Instant::now(),
                );
                let assets = realmhound_core::assets::get_asset_manager();
                for object in &update.new_objects {
                    let object_type = object.object_type as i32;
                    if assets.is_portal_object(object_type) {
                        let object_id = object.object_id();
                        let first_seen = !self.portal_spawns.contains_key(&object_id);
                        self.record_feed_event(FeedContextEvent::PortalSpawned { object_id });
                        self.portal_spawns
                            .entry(object_id)
                            .or_insert_with(std::time::Instant::now);
                        if first_seen && portal_alerts_armed {
                            if let Some(dungeon) =
                                crate::dungeon_sound::dungeon_from_portal_type(object_type)
                            {
                                self.play_dungeon_sound(
                                    dungeon,
                                    realmhound_core::settings::DungeonTriggerKind::Portal,
                                );
                            }
                        }
                    }
                }

                // Forward encounter spawns to live feed
                for encounter in extract_encounter_spawns(&update.new_objects) {
                    self.add_encounter(
                        encounter.object_id,
                        encounter.sprite_id,
                        encounter.name.clone(),
                    );
                }

                // Keyper crystal-tower wave: the first wave (~33% realm score)
                // has no chat taunt, so detect it from the tower entities. The
                // realm-scoped latch (reset on Keyper spawn / map change)
                // collapses the repeated tower spawns into one notification per
                // wave. Suppress join-time replays like other realm cues.
                if !self.keyper_towers_announced
                    && update
                        .new_objects
                        .iter()
                        .any(|o| realmhound_core::keyper::is_keyper_tower(o.object_type as i32))
                {
                    let in_join_settle = self
                        .realm_entered_at
                        .map(|t| t.elapsed() < REALM_JOIN_SETTLE)
                        .unwrap_or(false);
                    if !in_join_settle {
                        self.on_keyper_cue(realmhound_core::keyper::KeyperCue::TowersAppeared);
                    }
                }

                // Process removed objects
                for &object_id in &update.drops {
                    self.loot_tracker.on_entity_dropped(object_id, time_ms);
                    self.loot_tracker.on_entity_removed(object_id);
                    self.combat.on_object_removed(object_id, time_ms as i64);
                    self.remove_encounter(object_id);
                    self.pet_object_buffer.remove(&object_id);
                }
            }
            GameEvent::NewTickReceived(ref new_tick, time_ms) => {
                // Update character inventory from parsed stat data
                if let Some(player_id) = self.session.player.object_id {
                    if let Some(status) = new_tick.find_status(player_id) {
                        if let Some(char_id) = self.session.player.char_id {
                            if let Some(inv) = parse_player_inventory(status) {
                                if self.account_data.characters_mut().apply_newtick_inventory(
                                    char_id,
                                    inv.equipment,
                                    inv.inventory,
                                    inv.backpack,
                                    inv.backpack_ext,
                                    inv.belt,
                                ) {
                                    self.account_data.mark_dirty();
                                    self.char_view_gen += 1;
                                    self.inventory_gen += 1;
                                }
                            }
                            // Skin/dyes can arrive without inventory stats, so sync
                            // them independently of the inventory parse.
                            let appearance = parse_player_appearance(status);
                            if self.account_data.characters_mut().apply_appearance(
                                char_id,
                                appearance.skin,
                                appearance.tex1,
                                appearance.tex2,
                            ) {
                                self.account_data.mark_dirty();
                                self.char_view_gen += 1;
                            }
                        }
                    }
                }

                // Update pet inventory from NewTick
                // Reconcile the buffered active-pet instance id first: an
                // ActivePetUpdate that arrived before the character id was known
                // (early in map load) is applied here so live updates map to the
                // correct pet even if the initial event was dropped.
                if let Some(active_pet_id) = self.session.player.active_pet_instance_id {
                    self.apply_active_pet(active_pet_id);
                }
                if let Some(pet_id) = self.session.player.pet_object_id {
                    if let Some(status) = new_tick.find_status(pet_id) {
                        self.apply_pet_object(status);
                    }
                }
                // If the pet was just detected this tick (map-load proximity
                // latch), replay its buffered spawn status so its inventory +
                // identity populate without waiting for an API refresh.
                self.enrich_detected_pet();

                // Track vault chest inventory updates from NewTick
                let vault_type = if self.session.player.is_seasonal == Some(true) {
                    VaultType::Seasonal
                } else {
                    VaultType::Regular
                };

                let mut vault_updated = false;

                let detect_page_from_changes =
                    |items: &[LiveVaultItem], changes: &[(usize, i32)]| -> Option<usize> {
                        if changes.is_empty() {
                            return None;
                        }
                        let num_pages = (items.len() + 7) / 8;
                        for page in 0..num_pages {
                            let start = page * 8;
                            let mut all_match = true;
                            for &(slot, item_id) in changes {
                                let idx = start + slot;
                                let stored_id = items.get(idx).map(|i| i.item_id).unwrap_or(-1);
                                if stored_id != item_id {
                                    all_match = false;
                                    break;
                                }
                            }
                            if all_match {
                                return Some(page);
                            }
                        }
                        None
                    };

                // Check vault chest for updates
                if let Some(vault_id) = self.session.vault.chest_object_id {
                    if let Some(status) = new_tick.find_status(vault_id) {
                        let changes = extract_inventory_changes(status);
                        if !changes.is_empty() {
                            let storage = self.account_data.get_vault(vault_type);
                            if let Some(page) =
                                detect_page_from_changes(&storage.vault_items, &changes)
                            {
                                if self.session.vault.active_vault_page != Some(page) {
                                    self.session.vault.active_vault_page = Some(page);
                                }
                            } else if let Some(page) = self.session.vault.active_vault_page {
                                let storage = self.account_data.get_vault_mut(vault_type);
                                for (slot, item_id) in changes {
                                    let abs_idx = page * 8 + slot;
                                    if storage.update_vault_slot(abs_idx, item_id) {
                                        vault_updated = true;
                                    }
                                }
                            }
                        }
                    }
                }

                // Check material chest for updates
                if let Some(material_id) = self.session.vault.material_chest_object_id {
                    if let Some(status) = new_tick.find_status(material_id) {
                        let changes = extract_inventory_changes(status);
                        if !changes.is_empty() {
                            let storage = self.account_data.get_vault(vault_type);
                            if let Some(page) =
                                detect_page_from_changes(&storage.material_items, &changes)
                            {
                                if self.session.vault.active_material_page != Some(page) {
                                    self.session.vault.active_material_page = Some(page);
                                }
                            } else if let Some(page) = self.session.vault.active_material_page {
                                let storage = self.account_data.get_vault_mut(vault_type);
                                for (slot, item_id) in changes {
                                    let abs_idx = page * 8 + slot;
                                    if storage.update_material_slot(abs_idx, item_id) {
                                        vault_updated = true;
                                    }
                                }
                            }
                        }
                    }
                }

                // Check gift chest for updates
                if let Some(gift_id) = self.session.vault.gift_chest_object_id {
                    if let Some(status) = new_tick.find_status(gift_id) {
                        let changes = extract_inventory_changes(status);
                        if !changes.is_empty() {
                            let storage = self.account_data.get_vault(vault_type);
                            // Gift items are stored reversed relative to the packet
                            // order, so match and update through the mirrored index
                            // mapping. Using the plain page layout here would never
                            // match and the fallback would clobber page 0 (the row
                            // shown at the top of the grid).
                            if let Some(page) = storage.find_matching_gift_display_page(&changes) {
                                if self.session.vault.active_gift_page != Some(page) {
                                    self.session.vault.active_gift_page = Some(page);
                                }
                            } else if let Some(page) = self.session.vault.active_gift_page {
                                let storage = self.account_data.get_vault_mut(vault_type);
                                for (slot, item_id) in changes {
                                    if let Some(abs_idx) = storage.gift_display_index(page, slot) {
                                        if storage.update_gift_slot(abs_idx, item_id) {
                                            vault_updated = true;
                                        }
                                    }
                                }
                            }
                        }
                    }
                }

                // Check potion storage for updates
                if let Some(potion_id) = self.session.vault.potion_storage_object_id {
                    if let Some(status) = new_tick.find_status(potion_id) {
                        let changes = extract_inventory_changes(status);
                        if !changes.is_empty() {
                            let storage = self.account_data.get_vault(vault_type);
                            if let Some(page) =
                                detect_page_from_changes(&storage.potion_items, &changes)
                            {
                                if self.session.vault.active_potion_page != Some(page) {
                                    self.session.vault.active_potion_page = Some(page);
                                }
                            } else if let Some(page) = self.session.vault.active_potion_page {
                                let storage = self.account_data.get_vault_mut(vault_type);
                                for (slot, item_id) in changes {
                                    let abs_idx = page * 8 + slot;
                                    if storage.update_potion_slot(abs_idx, item_id) {
                                        vault_updated = true;
                                    }
                                }
                            }
                        }
                    }
                }

                if vault_updated {
                    self.vault_view_gen += 1;
                    self.inventory_gen += 1;
                    // In-session vault moves mutate the canonical account vault.
                    // Bump the account generation (marks dirty + refreshes the
                    // published account snapshot) so the periodic save persists
                    // the move AND account_data consumers (e.g. QuestPanel item
                    // counts) stay consistent with the live vault view.
                    self.account_data.bump_generation();
                }

                // Update player stats from NewTick
                if let Some(player_id) = self.session.player.object_id {
                    if let Some(status) = new_tick.find_status(player_id) {
                        self.loot_tracker
                            .on_player_stats(player_id, status, time_ms);
                        // Fold NewTick stat deltas (e.g. a stat maxed mid-run)
                        // into the live stats accumulator.
                        self.merge_live_stats(status);
                    }
                }
                // Keep the live character's alive fame current from the observed
                // CurrFame, rather than only after a full account refresh.
                self.sync_live_fame();
                // An empty BloodRitual spawn snapshot is only conclusive once the
                // window in which the game reports the active id has passed.
                self.settle_blood_ritual(time_ms as i64);
                // Keep the engine's copy of the character's ritual, crucible and pet
                // current, so the next fight finalised is stamped with them.
                self.push_local_snapshot();

                // Update entity positions/stats for loot tracking
                for status in &new_tick.statuses {
                    self.loot_tracker
                        .on_object_update(status.object_id, status, time_ms);
                    self.combat
                        .on_object_status(status.object_id, status, time_ms as i64);
                    // The Blood Ritual's active tier rides the player's own status as a string
                    // stat (155) holding the definition id; empty means none is active. It is
                    // only ever toggled in Nexus, so the last value seen is the one that applies
                    // to any fight the character walks into afterwards.
                    if Some(status.object_id) == self.session.player.object_id {
                        for stat in &status.stats {
                            if stat.stat_type_id == 155 {
                                let id = stat.string_stat_value.as_deref().unwrap_or("");
                                self.apply_blood_ritual_stat(id, false, time_ms as i64);
                            }
                        }
                    }
                }

                // Fold deferred combat tallies onto the character cache.
                self.fold_deferred_combat();

                // Process pending bags and write to database. Only collect the
                // combat tracker's recent boss fights when pending bags exist so
                // idle 5 Hz ticks don't clone up to 200 fight names.
                if self.loot_tracker.has_pending_bags_for_tick() {
                    let (recent_kills, recent_fights) = self.recent_boss_fights_for_loot();
                    self.loot_tracker.set_recent_boss_kills(recent_kills);
                    self.loot_tracker.set_recent_boss_fights(recent_fights);
                }
                #[cfg(feature = "latency-diagnostics")]
                let loot_started = std::time::Instant::now();
                let new_drops = self.loot_tracker.on_tick(time_ms);
                #[cfg(feature = "latency-diagnostics")]
                {
                    let duration = loot_started.elapsed();
                    if duration >= std::time::Duration::from_millis(100) {
                        tracing::warn!(
                            "[LATENCY][STORAGE] operation=loot_on_tick duration_ms={} \
                             drop_count={} item_count={}",
                            duration.as_millis(),
                            new_drops.len(),
                            new_drops.iter().map(|drop| drop.items.len()).sum::<usize>()
                        );
                    }
                }

                // Finalize any killed / timed-out fights.
                self.combat.on_tick(time_ms as i64);

                // Push new loot drops to live feed and play sounds (only build
                // the enchant sound catalog when drops actually occurred).
                let enchant_ctx = (!new_drops.is_empty())
                    .then(|| self.enchant_sound_context())
                    .flatten();
                for drop in &new_drops {
                    // A core-boss bag latches its realm-event card to Completed
                    // even when the core (e.g. Towering Perfection) was never seen
                    // dying and only its segments were damaged; a Moonlight
                    // Village bag is what clears the (invulnerable) dancers/Umi;
                    // a bag holding the boss's Mark proves the main boss died even
                    // when its kill was never observed.
                    self.combat.on_boss_loot(
                        drop.mob_type,
                        drop.player.map_seed,
                        drop.timestamp,
                        &drop
                            .items
                            .iter()
                            .map(|item| item.item_id)
                            .collect::<Vec<i32>>(),
                    );
                    self.record_live_event(LiveEventView::Loot(drop.clone()));
                    self.live_loot.push(drop.clone());
                    self.emit(WorkerAction::Audio(AudioCommand::PlayForBag(drop.bag_type)));
                    // Shiny-loot notification keyed off the shiny item's own bag
                    // tier (or the shiny pet-stone list).
                    if let Some(tier) = shiny_bag_tier(drop.items.iter().map(|item| item.item_id)) {
                        self.emit(WorkerAction::Audio(AudioCommand::PlayForBagShiny(tier)));
                    }
                    if let Some((ref settings, ref catalog)) = enchant_ctx {
                        self.play_enchant_sounds(drop, settings, catalog);
                    }
                }

                // Invalidate autocomplete cache when new drops added
                if !new_drops.is_empty() {
                    self.loot_history_rev = self.loot_history_rev.wrapping_add(1);
                }
            }
            GameEvent::InvSwapReceived(ref inv_swap) => {
                let vault_type = if self.session.player.is_seasonal == Some(true) {
                    VaultType::Seasonal
                } else {
                    VaultType::Regular
                };

                let mut vault_updated = false;
                let from = &inv_swap.slot_from;
                let to = &inv_swap.slot_to;

                let chest_id = self.session.vault.chest_object_id;
                let material_id = self.session.vault.material_chest_object_id;
                let gift_id = self.session.vault.gift_chest_object_id;
                let potion_id = self.session.vault.potion_storage_object_id;
                let char_id = self.session.player.char_id;

                let get_item = |storage: &realmhound_core::vault::LiveVaultStorage,
                                obj_id: i32,
                                slot_id: i32|
                 -> Option<LiveVaultItem> {
                    let idx = slot_id as usize;
                    if Some(obj_id) == chest_id {
                        storage.get_vault_item(idx)
                    } else if Some(obj_id) == material_id {
                        storage.get_material_item(idx)
                    } else if Some(obj_id) == gift_id {
                        storage.get_gift_item(idx)
                    } else if Some(obj_id) == potion_id {
                        storage.get_potion_item(idx)
                    } else {
                        None
                    }
                };

                let set_item = |storage: &mut realmhound_core::vault::LiveVaultStorage,
                                obj_id: i32,
                                slot_id: i32,
                                item: LiveVaultItem|
                 -> bool {
                    let idx = slot_id as usize;
                    if Some(obj_id) == chest_id {
                        storage.set_vault_item(idx, item)
                    } else if Some(obj_id) == material_id {
                        storage.set_material_item(idx, item)
                    } else if Some(obj_id) == gift_id {
                        storage.set_gift_item(idx, item)
                    } else if Some(obj_id) == potion_id {
                        storage.set_potion_item(idx, item)
                    } else {
                        false
                    }
                };

                // Read enchant data from the canonical character cache (must reflect
                // inventory applied earlier in this same batch). The packet's item
                // type stays authoritative for the vault item's id, but the whole
                // slot breakdown (filled + empty + locked) comes from the cached
                // character item so empty-but-slotted items keep their rarity.
                let to_char = char_id
                    .and_then(|cid| self.account_data.characters.item_at_slot(cid, to.slot_id));
                let from_char = char_id
                    .and_then(|cid| self.account_data.characters.item_at_slot(cid, from.slot_id));
                let vault_item = |item_type: i32,
                                  char_item: Option<&realmhound_core::vault::CharacterItem>|
                 -> LiveVaultItem {
                    match char_item {
                        Some(c) => LiveVaultItem {
                            item_id: item_type,
                            enchant_ids: c.enchant_ids.clone(),
                            empty_enchant_slots: c.empty_enchant_slots,
                            locked_enchant_slots: c.locked_enchant_slots,
                        },
                        None => LiveVaultItem::new(item_type),
                    }
                };

                let storage = self.account_data.get_vault_mut(vault_type);

                let from_item = get_item(storage, from.object_id, from.slot_id);
                let to_item = get_item(storage, to.object_id, to.slot_id);

                if let Some(to_item_data) = to_item {
                    if set_item(storage, from.object_id, from.slot_id, to_item_data) {
                        vault_updated = true;
                    }
                } else if [chest_id, material_id, gift_id, potion_id]
                    .contains(&Some(from.object_id))
                {
                    let new_item = vault_item(to.item_type, to_char.as_ref());
                    if set_item(storage, from.object_id, from.slot_id, new_item) {
                        vault_updated = true;
                    }
                }

                if let Some(from_item_data) = from_item {
                    if set_item(storage, to.object_id, to.slot_id, from_item_data) {
                        vault_updated = true;
                    }
                } else if [chest_id, material_id, gift_id, potion_id].contains(&Some(to.object_id))
                {
                    let new_item = vault_item(from.item_type, from_char.as_ref());
                    if set_item(storage, to.object_id, to.slot_id, new_item) {
                        vault_updated = true;
                    }
                }

                if vault_updated {
                    self.vault_view_gen += 1;
                    self.inventory_gen += 1;
                    // In-session vault moves mutate the canonical account vault.
                    // Bump the account generation (marks dirty + refreshes the
                    // published account snapshot) so the periodic save persists
                    // the move AND account_data consumers (e.g. QuestPanel item
                    // counts) stay consistent with the live vault view.
                    self.account_data.bump_generation();
                }
            }
        }

        // Settle the Live Feed dungeon timer once a run has ended. The freeze is
        // targeted by map seed so it lands on the correct row even though the
        // Broadcast for a new dungeon is emitted before this run's flush.
        self.forward_dungeon_freeze();
        // Cards completed by a loot bag change no fight count, so the Combat
        // History panel cannot poll them up: push the change to it.
        self.forward_combat_history_changes();
    }

    /// Drain a pending dungeon-run freeze from the CombatManager and forward it
    /// to the Live Feed so its run timer settles to the committed per-run value.
    fn forward_dungeon_freeze(&mut self) {
        if let Some((map_seed, elapsed_ms)) = self.combat.take_dungeon_freeze() {
            // Incomplete runs write to `dungeon_time_totals` without recording
            // a fight, so bump `combat_history_rev` so Trophy Hall refreshes.
            self.combat_history_rev = self.combat_history_rev.wrapping_add(1);
            self.record_feed_event(FeedContextEvent::DungeonTimerFrozen {
                map_seed,
                elapsed_ms,
            });
        }
    }

    /// Drain the fight cards the CombatManager changed without recording a new
    /// fight (loot bags completing escaped fights) and tell the open Combat
    /// History view to re-read its summaries. Awards for those cards are already
    /// reconciled by the manager.
    fn forward_combat_history_changes(&mut self) {
        let persisted = self.combat.take_persisted_fights_dirty();
        let changed = !self.combat.take_pending_history_changes().is_empty();
        if persisted || changed {
            self.combat_history_rev = self.combat_history_rev.wrapping_add(1);
        }
    }

    /// Handle a resolved Keyper-event cue: push its Live Feed entry and maintain
    /// the tower-wave latch. A Keyper spawn means the towers were just
    /// destroyed, so it resets the latch to arm the next tower wave.
    fn on_keyper_cue(&mut self, cue: realmhound_core::keyper::KeyperCue) {
        use realmhound_core::keyper::{KeyperCue, KEYPER_BOSS_ID, KEYPER_TOWER_SPRITE_ID};
        match cue {
            KeyperCue::KeyperSpawned => {
                let name = realmhound_core::assets::get_asset_manager()
                    .object_name(KEYPER_BOSS_ID)
                    .unwrap_or_else(|| "The Keyper".to_string());
                self.keyper_towers_announced = false;
                if self.should_play_boss_call(KEYPER_BOSS_ID, &name) {
                    self.play_realm_event_sound(KEYPER_BOSS_ID, &name, None);
                }
                self.record_live_event(LiveEventView::BossCall {
                    boss_id: KEYPER_BOSS_ID,
                    name,
                    server_name: self.feed.current.server_name.clone(),
                    realm_name: self.feed.current.realm_name.clone(),
                });
            }
            KeyperCue::TowersAppeared => {
                // Already announced this wave (taunt + nearby tower entities can
                // both arrive): notify once, until the next Keyper spawn / realm
                // change re-arms the latch.
                if self.keyper_towers_announced {
                    return;
                }
                self.keyper_towers_announced = true;
                if self.should_play_boss_call(KEYPER_TOWER_SPRITE_ID, "Keyper Towers") {
                    self.play_realm_event_sound(KEYPER_TOWER_SPRITE_ID, "Keyper Towers", None);
                }
                self.record_live_event(LiveEventView::BossCall {
                    boss_id: KEYPER_TOWER_SPRITE_ID,
                    name: "Keyper Towers".to_string(),
                    server_name: self.feed.current.server_name.clone(),
                    realm_name: self.feed.current.realm_name.clone(),
                });
            }
        }
    }

    /// Decide whether a dungeon alert should fire for this map and update the
    /// stored signature to dedup repeated MapInfo packets. Fires for any
    /// distinct dungeon entry; the caller maps the modifier set to a specific
    /// alert sound via [`outline_kind`](realmhound_core::dungeon_modifiers::outline_kind).
    ///
    /// Returns `true` exactly once per distinct dungeon entry.
    fn update_dungeon_alert(
        last_sig: &mut Option<(i32, String, Vec<String>, Option<String>)>,
        is_dungeon: bool,
        fp: i32,
        display_name: &str,
        modifiers: &[String],
        grade: &Option<String>,
    ) -> bool {
        if !is_dungeon {
            *last_sig = None;
            return false;
        }
        let sig = (
            fp,
            display_name.to_string(),
            modifiers.to_vec(),
            grade.clone(),
        );
        if last_sig.as_ref() == Some(&sig) {
            return false;
        }
        *last_sig = Some(sig);
        true
    }
}

/// Parse a captured packet into a typed `ParsedPacket`, logging unparsed
/// incoming packets at trace level so nothing is silently dropped.
fn parse_packet_for_processing(packet: &Packet) -> Option<ParsedPacket> {
    let packet_type = packet.packet_type();
    if packet_type != realmhound_core::protocol::PacketType::Unknown
        && packet.incoming != packet_type.is_incoming()
    {
        let (server_ip, server_port, local_port) = if packet.incoming {
            (packet.src_ip, packet.src_port, packet.dst_port)
        } else {
            (packet.dst_ip, packet.dst_port, packet.src_port)
        };
        tracing::warn!(
            "[CAPTURE] id={} ({}) direction mismatch: observed={} expected={} server={}:{} local_port={} len={}",
            packet.header.raw_id,
            packet.type_name(),
            if packet.incoming { "server->local" } else { "local->server" },
            if packet_type.is_incoming() { "server->local" } else { "local->server" },
            server_ip,
            server_port,
            local_port,
            packet.payload.len(),
        );
    }

    let result = parse_packet_with_status(packet.packet_type(), &packet.payload);

    if packet.incoming {
        match &result.packet {
            Some(_) if result.fully_parsed => {
                tracing::trace!(
                    "[CAPTURE] id={} ({}) fully parsed (len={})",
                    packet.header.raw_id,
                    packet.type_name(),
                    packet.payload.len(),
                );
            }
            Some(_) => {
                let unread = &packet.payload[result.bytes_consumed..];
                tracing::warn!(
                    "[CAPTURE] id={} ({}) partially parsed (len={}, consumed={}, unread={})",
                    packet.header.raw_id,
                    packet.type_name(),
                    packet.payload.len(),
                    result.bytes_consumed,
                    unread.len(),
                );
            }
            None => {
                tracing::debug!(
                    "[CAPTURE] id={} ({}) parse failed (len={}, consumed={})",
                    packet.header.raw_id,
                    packet.type_name(),
                    packet.payload.len(),
                    result.bytes_consumed,
                );
            }
        }
    }

    result.packet
}

#[cfg(test)]
mod dungeon_alert_tests {
    use super::PacketProcessor;
    use realmhound_core::dungeon_modifiers::{outline_kind, OutlineKind};

    fn modifiers(tokens: &[&str]) -> Vec<String> {
        tokens.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn fires_once_for_repeated_mapinfo() {
        let mut sig = None;
        let mods = modifiers(&["DIMITUS", "WEAKBOSS_3"]);
        assert!(PacketProcessor::update_dungeon_alert(
            &mut sig,
            true,
            1,
            "Snake Pit",
            &mods,
            &None
        ));
        assert!(!PacketProcessor::update_dungeon_alert(
            &mut sig,
            true,
            1,
            "Snake Pit",
            &mods,
            &None
        ));
    }

    #[test]
    fn fires_for_any_dungeon_entry() {
        // Sound selection is delegated to outline_kind; the dedup helper fires
        // for any dungeon entry, including plain (blue) ones.
        let mut sig = None;
        let mods = modifiers(&["WEAKBOSS_3"]);
        assert!(PacketProcessor::update_dungeon_alert(
            &mut sig,
            true,
            1,
            "Snake Pit",
            &mods,
            &None
        ));
    }

    #[test]
    fn does_not_fire_outside_dungeon() {
        let mut sig = None;
        let mods = modifiers(&["DIMITUS"]);
        assert!(!PacketProcessor::update_dungeon_alert(
            &mut sig, false, 0, "Nexus", &mods, &None
        ));
    }

    #[test]
    fn refires_after_leaving_and_reentering() {
        let mut sig = None;
        let mods = modifiers(&["DIMITUS"]);
        assert!(PacketProcessor::update_dungeon_alert(
            &mut sig,
            true,
            1,
            "Snake Pit",
            &mods,
            &None
        ));
        assert!(!PacketProcessor::update_dungeon_alert(
            &mut sig,
            false,
            0,
            "Nexus",
            &[],
            &None
        ));
        assert!(PacketProcessor::update_dungeon_alert(
            &mut sig,
            true,
            1,
            "Snake Pit",
            &mods,
            &None
        ));
    }

    #[test]
    fn refires_for_new_instance_same_signature() {
        // Two distinct dungeon instances with identical name/modifiers/grade but
        // different map seeds (fp) each fire.
        let mut sig = None;
        let mods = modifiers(&["DIMITUS"]);
        assert!(PacketProcessor::update_dungeon_alert(
            &mut sig,
            true,
            1,
            "Snake Pit",
            &mods,
            &None
        ));
        assert!(PacketProcessor::update_dungeon_alert(
            &mut sig,
            true,
            2,
            "Snake Pit",
            &mods,
            &None
        ));
    }

    #[test]
    fn fires_for_different_dungeon() {
        let mut sig = None;
        let mods = modifiers(&["DIMITUS"]);
        assert!(PacketProcessor::update_dungeon_alert(
            &mut sig,
            true,
            1,
            "Snake Pit",
            &mods,
            &None
        ));
        assert!(PacketProcessor::update_dungeon_alert(
            &mut sig,
            true,
            1,
            "Spider Den",
            &mods,
            &None
        ));
    }

    #[test]
    fn outline_kind_drives_sound_choice() {
        let _assets = crate::test_support::modifier_assets();
        // Dimitus -> golden (Dimitus alert), dangerous -> red (bad-mod warning),
        // anything else -> blue (no alert).
        assert_eq!(outline_kind(&modifiers(&["DIMITUS"])), OutlineKind::Golden);
        assert_eq!(outline_kind(&modifiers(&["EXPOSED_1"])), OutlineKind::Red);
        assert_eq!(outline_kind(&modifiers(&["WEAKBOSS_3"])), OutlineKind::Blue);
    }
}

#[cfg(test)]
mod owned_unlock_tests {
    use super::PacketProcessor;
    use realmhound_core::vault::AccountData;
    use realmhound_core::GameEvent;

    /// Packet 120 sends one list per forge; the latest list wins for its forge
    /// and the other forge's list is untouched.
    #[test]
    fn forge_blueprint_lists_are_stored_per_forge() {
        let mut processor = PacketProcessor::new_for_test(AccountData::new());

        processor.dispatch_event(GameEvent::ForgeUnlockedBlueprints {
            seasonal_forge: 0,
            item_ids: vec![8386, 4333],
        });
        processor.dispatch_event(GameEvent::ForgeUnlockedBlueprints {
            seasonal_forge: 1,
            item_ids: vec![306, 8386],
        });
        assert_eq!(
            *processor.account_data.unlocked_blueprints_regular,
            vec![8386, 4333]
        );
        assert_eq!(
            *processor.account_data.unlocked_blueprints_seasonal,
            vec![306, 8386]
        );

        // Re-entering the Nexus re-sends the regular list; it replaces the old
        // one (a removed unlock must not linger) without touching the seasonal.
        processor.dispatch_event(GameEvent::ForgeUnlockedBlueprints {
            seasonal_forge: 0,
            item_ids: vec![8386],
        });
        assert_eq!(
            *processor.account_data.unlocked_blueprints_regular,
            vec![8386]
        );
        assert_eq!(
            *processor.account_data.unlocked_blueprints_seasonal,
            vec![306, 8386]
        );
    }

    /// Apply a pet stone (as the client does) and the target pet skin becomes
    /// owned, so the stone itself then tags OWNED.
    #[test]
    fn applying_a_pet_stone_marks_its_skin_owned() {
        let assets = crate::test_support::asset_manager_guard();
        let manager = realmhound_core::assets::get_asset_manager();
        if let Some(dir) = realmhound_core::assets::find_assets_dir() {
            manager.set_assets_dir(&dir);
        }
        if !manager.try_load() {
            eprintln!("skipping: game assets not available");
            return;
        }
        drop(assets);
        // A real stone from the live assets, whatever this build ships with.
        let stone = (0..80_000).find(|id| manager.pet_skin_unlocked_id(*id).is_some());
        let Some(stone) = stone else {
            eprintln!("skipping: no pet stones in the assets");
            return;
        };
        let skin = manager.pet_skin_unlocked_id(stone).unwrap();

        let mut processor = PacketProcessor::new_for_test(AccountData::new());
        assert!(!processor.account_data.owned_wardrobe_ids.contains(&skin));
        processor.dispatch_event(GameEvent::PetStoneUsed { item_type: stone });
        assert!(
            processor.account_data.owned_wardrobe_ids.contains(&skin),
            "the applied stone's skin is recorded as owned"
        );
        // Applying the same stone again does not duplicate the entry.
        processor.dispatch_event(GameEvent::PetStoneUsed { item_type: stone });
        assert_eq!(
            processor
                .account_data
                .owned_wardrobe_ids
                .iter()
                .filter(|id| **id == skin)
                .count(),
            1
        );
        // A stone with no mapping (or an empty slot) records nothing.
        processor.dispatch_event(GameEvent::PetStoneUsed { item_type: -1 });
        processor.dispatch_event(GameEvent::PetStoneUsed { item_type: 0 });
    }

    /// Live unlock notifications accumulate once each; they are what gives pet
    /// skins an OWNED tag, since char/list lists no pet skins.
    #[test]
    fn observed_unlocks_accumulate_once() {
        let mut processor = PacketProcessor::new_for_test(AccountData::new());

        processor.dispatch_event(GameEvent::ObjectUnlocked {
            unlock_type: 1,
            unlock_id: 64979,
        });
        processor.dispatch_event(GameEvent::ObjectUnlocked {
            unlock_type: 2,
            unlock_id: 606,
        });
        // The same id again (another character, or a re-sent notification).
        processor.dispatch_event(GameEvent::ObjectUnlocked {
            unlock_type: 1,
            unlock_id: 64979,
        });
        assert_eq!(*processor.account_data.owned_wardrobe_ids, vec![64979, 606]);

        // A nonsense id is ignored.
        processor.dispatch_event(GameEvent::ObjectUnlocked {
            unlock_type: 1,
            unlock_id: 0,
        });
        assert_eq!(processor.account_data.owned_wardrobe_ids.len(), 2);
    }
}

#[cfg(test)]
mod vault_persistence_tests {
    use super::PacketProcessor;
    use realmhound_core::protocol::packets::{InvSwapPacket, SlotObjectData};
    use realmhound_core::vault::{AccountData, LiveVaultItem};
    use realmhound_core::GameEvent;

    /// An incremental in-session vault move (via `InvSwapReceived`) must land in
    /// the canonical `account_data` vault and survive a save -> reload round-trip.
    #[test]
    fn incremental_vault_move_survives_save_reload() {
        // Seed a regular vault page (8 slots): item 1000 in slot 0, slot 1 empty.
        let mut account_data = AccountData::new();
        account_data.regular_vault_mut().vault_items = vec![LiveVaultItem::default(); 8];
        account_data.regular_vault_mut().vault_items[0] = LiveVaultItem::new(1000);

        let mut processor = PacketProcessor::new_for_test(account_data);

        // Live in a non-seasonal char with the vault chest open (object id 100).
        processor.session.player.is_seasonal = Some(false);
        processor.session.vault.chest_object_id = Some(100);

        // Move the item from vault slot 0 to the empty vault slot 1.
        let event = GameEvent::InvSwapReceived(InvSwapPacket {
            time: 0,
            player_x: 0.0,
            player_y: 0.0,
            slot_from: SlotObjectData {
                object_id: 100,
                slot_id: 0,
                item_type: 1000,
            },
            slot_to: SlotObjectData {
                object_id: 100,
                slot_id: 1,
                item_type: -1,
            },
        });
        processor.dispatch_event(event);

        // The canonical account vault reflects the move and is marked dirty.
        let vault = &processor.account_data.regular_vault;
        assert_eq!(
            vault.vault_items[0].item_id, -1,
            "source slot should be empty"
        );
        assert_eq!(
            vault.vault_items[1].item_id, 1000,
            "item should have moved to slot 1"
        );
        assert!(
            processor.account_data.is_dirty(),
            "vault move must mark account_data dirty"
        );

        // Save -> reload round-trip (serde, mirroring the on-disk JSON format).
        let json = serde_json::to_string(&processor.account_data).expect("serialize");
        let reloaded: AccountData = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(
            reloaded.regular_vault.vault_items[1].item_id, 1000,
            "moved item must persist across save/reload"
        );
        assert_eq!(reloaded.regular_vault.vault_items[0].item_id, -1);
    }

    #[cfg(test)]
    mod combat_award_retry_tests {
        use super::PacketProcessor;
        use realmhound_core::vault::{AccountData, CachedCharacter};

        #[test]
        fn missing_stat_awards_apply_after_character_appears() {
            let mut processor = PacketProcessor::new_for_test(AccountData::new());
            processor.pending_stat_awards.insert(77, (2, 3, 4));

            processor.fold_deferred_combat();
            assert_eq!(processor.pending_stat_awards.get(&77), Some(&(2, 3, 4)));

            processor
                .account_data
                .characters_mut()
                .characters
                .push(CachedCharacter {
                    char_id: 77,
                    ..Default::default()
                });
            processor.fold_deferred_combat();

            assert!(processor.pending_stat_awards.is_empty());
            let character = &processor.account_data.characters.characters[0];
            assert_eq!(
                (
                    character.lone_fighter,
                    character.last_hero_standing,
                    character.most_damage_taken,
                ),
                (2, 3, 4)
            );
        }
    }
}

#[cfg(test)]
mod live_pet_tests {
    use super::PacketProcessor;
    use realmhound_core::protocol::data::{ObjectStatusData, StatData, StatType, WorldPosData};
    use realmhound_core::stream::ConnectionKey;
    use realmhound_core::vault::AccountData;
    use realmhound_core::GameEvent;
    use std::net::Ipv4Addr;

    fn stat(stat_type: StatType, value: i32) -> StatData {
        StatData {
            stat_type_id: 0,
            stat_type,
            stat_value: value,
            stat_value_two: 0,
            string_stat_value: None,
        }
    }

    fn pet_status(object_id: i32) -> ObjectStatusData {
        ObjectStatusData {
            object_id,
            pos: WorldPosData { x: 0.0, y: 0.0 },
            stats: vec![
                stat(StatType::PetType, 4321),
                stat(StatType::Inventory0, 999),
            ],
        }
    }

    /// A pet equipped in a prior session emits no live inventory deltas: its full
    /// inventory arrives only in the spawn `Update`, which is processed before the
    /// `ActivePetUpdate` establishes the instance mapping. The buffered spawn
    /// status must be replayed when the mapping is learned, so the pet is not
    /// hidden (`inventory_slots == 0`) in the Pet Inventories aggregate.
    #[test]
    fn active_pet_after_spawn_backfills_buffered_inventory() {
        let mut account_data = AccountData::new();
        account_data
            .characters_mut()
            .add_new_character(1232, 0, 0, false);

        let mut processor = PacketProcessor::new_for_test(account_data);

        // Verified main account (required to apply live pet state).
        processor.session.connection.main_connection = Some(ConnectionKey::new(
            Ipv4Addr::new(127, 0, 0, 1),
            1000,
            Ipv4Addr::new(127, 0, 0, 1),
            2050,
        ));
        processor.session.connection.pending_account_verification = false;
        processor.session.player.char_id = Some(1232);
        processor.session.player.pet_object_id = Some(500);

        // Spawn Update processed before the mapping is known: buffer only.
        processor.pet_object_buffer.insert(500, pet_status(500));

        // The active-pet packet arrives later, establishing the instance mapping.
        processor.dispatch_event(GameEvent::ActivePetChanged { instance_id: 77 });

        let pet = processor
            .account_data
            .characters
            .get_pet(77, false)
            .expect("placeholder pet created in regular pool");
        assert!(
            pet.inventory_slots > 0,
            "buffered spawn inventory must backfill so the pet is not hidden"
        );
        assert_eq!(
            pet.pet_type, 4321,
            "identity should backfill from spawn status"
        );
    }
}

#[cfg(test)]
mod join_gate_tests {
    use super::{PacketProcessor, REALM_JOIN_SETTLE};
    use crate::processing::contract::LiveEventView;
    use crate::processing::realm_discovery::DiscoveryEvent;
    use realmhound_core::assets::get_asset_manager;
    use realmhound_core::protocol::TextPacket;
    use realmhound_core::vault::AccountData;
    use realmhound_core::GameEvent;

    fn map_changed(max_realm_score: i32) -> GameEvent {
        GameEvent::MapChanged {
            name: "Realm".to_string(),
            display_name: "Realm of the Mad God".to_string(),
            realm_name: "NexusPortal.Mesa".to_string(),
            fp: 1,
            current_realm_score: 0,
            max_realm_score,
            allows_api: true,
            is_dungeon: false,
            dungeon_modifiers: Vec::new(),
            dungeon_grade: None,
        }
    }

    /// A Beer God spawn taunt (resolves to a boss_id via the embedded assets).
    fn skull_shrine_taunt() -> GameEvent {
        GameEvent::TextReceived(TextPacket {
            name: "Oryx the Mad God".to_string(),
            object_id: 100,
            num_stars: 0,
            bubble_time: 0,
            recipient: String::new(),
            text: r#"Beer God{"k":"stringlist.Beer_Encounter_Spawner.new.0"}"#.to_string(),
            clean_text: "Beer God".to_string(),
            is_supporter: false,
            star_background: 0,
        })
    }

    fn boss_calls(processor: &PacketProcessor) -> usize {
        processor
            .live_events
            .events
            .iter()
            .filter(|e| matches!(e.event, LiveEventView::BossCall { .. }))
            .count()
    }

    /// Load the real extracted game assets so boss taunts resolve to a boss_id.
    /// Returns `false` (test should skip) when assets aren't available.
    fn assets_ready() -> Option<std::sync::MutexGuard<'static, ()>> {
        let guard = crate::test_support::asset_manager_guard();
        let mgr = get_asset_manager();
        if let Some(dir) = realmhound_core::assets::find_assets_dir() {
            mgr.set_assets_dir(&dir);
        }
        if !mgr.try_load() || mgr.object_id_for_name("Beer God").is_none() {
            eprintln!("skipping: game assets not available");
            return None;
        }
        Some(guard)
    }

    #[test]
    fn entering_realm_arms_and_nexus_disarms_the_join_gate() {
        let mut processor = PacketProcessor::new_for_test(AccountData::new());
        processor.dispatch_event(map_changed(100));
        assert!(
            processor.realm_entered_at.is_some(),
            "realm entry arms the gate"
        );
        let crystal = GameEvent::TextReceived(TextPacket {
            name: "#Mysterious Crystal".to_string(),
            object_id: 123,
            num_stars: 0,
            bubble_time: 3,
            recipient: String::new(),
            text: "Help me...".to_string(),
            clean_text: String::new(),
            is_supporter: false,
            star_background: 0,
        });
        processor.dispatch_event(crystal.clone());
        processor.dispatch_event(crystal);
        let notifications: Vec<bool> = processor
            .feed_context()
            .events
            .iter()
            .filter_map(|entry| match &entry.event {
                crate::processing::contract::FeedContextEvent::Discovery {
                    event: DiscoveryEvent::CrystalMessage { notify, .. },
                    ..
                } => Some(*notify),
                _ => None,
            })
            .collect();
        assert_eq!(
            notifications,
            vec![true, false],
            "join-time Crystal discovery is retained and notifies only once"
        );
        assert_eq!(boss_calls(&processor), 0);
        processor.dispatch_event(map_changed(0));
        assert!(
            processor.realm_entered_at.is_none(),
            "nexus/dungeon disarms the gate"
        );
    }

    #[test]
    fn boss_taunt_within_settle_window_is_suppressed() {
        let Some(_assets) = assets_ready() else {
            return;
        };
        let mut processor = PacketProcessor::new_for_test(AccountData::new());
        processor.dispatch_event(map_changed(100));
        processor.dispatch_event(skull_shrine_taunt());
        assert_eq!(
            boss_calls(&processor),
            0,
            "join-time replay must be suppressed"
        );
    }

    #[test]
    fn boss_taunt_after_settle_window_notifies() {
        let Some(_assets) = assets_ready() else {
            return;
        };
        let mut processor = PacketProcessor::new_for_test(AccountData::new());
        processor.dispatch_event(map_changed(100));
        // Pretend we entered the realm well before the settle window.
        processor.realm_entered_at = Some(
            std::time::Instant::now() - (REALM_JOIN_SETTLE + std::time::Duration::from_secs(1)),
        );
        processor.dispatch_event(skull_shrine_taunt());
        assert_eq!(
            boss_calls(&processor),
            1,
            "genuine spawn after join must notify"
        );
    }

    #[test]
    fn boss_taunt_outside_a_realm_notifies() {
        let Some(_assets) = assets_ready() else {
            return;
        };
        let mut processor = PacketProcessor::new_for_test(AccountData::new());
        // No realm entry recorded (e.g. dungeon): the gate is inactive.
        processor.dispatch_event(map_changed(0));
        processor.dispatch_event(skull_shrine_taunt());
        assert_eq!(boss_calls(&processor), 1);
    }

    fn jotunn_announcement() -> GameEvent {
        GameEvent::TextReceived(TextPacket {
            name: "#Jotunn".to_string(),
            object_id: realmhound_core::assets::JOTUNN_BOSS_ID,
            num_stars: 0,
            bubble_time: 0,
            recipient: String::new(),
            text: "Come face me in the Runic Tundra!".to_string(),
            clean_text: "Come face me in the Runic Tundra!".to_string(),
            is_supporter: false,
            star_background: 0,
        })
    }

    #[test]
    fn jotunn_announcement_after_settle_notifies() {
        let mut processor = PacketProcessor::new_for_test(AccountData::new());
        processor.dispatch_event(map_changed(100));
        processor.realm_entered_at = Some(
            std::time::Instant::now() - (REALM_JOIN_SETTLE + std::time::Duration::from_secs(1)),
        );
        processor.dispatch_event(jotunn_announcement());
        assert_eq!(boss_calls(&processor), 1);
        let window = processor.live_event_window();
        let call = window.events.iter().find_map(|entry| {
            if let crate::processing::contract::LiveEventView::BossCall { boss_id, name, .. } =
                &entry.event
            {
                Some((*boss_id, name.as_str()))
            } else {
                None
            }
        });
        assert_eq!(
            call,
            Some((realmhound_core::assets::JOTUNN_BOSS_ID, "Jotunn"))
        );
    }

    #[test]
    fn jotunn_announcement_within_settle_is_suppressed() {
        let mut processor = PacketProcessor::new_for_test(AccountData::new());
        processor.dispatch_event(map_changed(100));
        processor.dispatch_event(jotunn_announcement());
        let window = processor.live_event_window();
        assert!(!window.events.iter().any(|entry| matches!(
            &entry.event,
            crate::processing::contract::LiveEventView::BossCall { .. }
        )));
    }
}

#[cfg(test)]
mod keyper_tests {
    use super::{PacketProcessor, REALM_JOIN_SETTLE};
    use crate::processing::contract::{FeedContextEvent, LiveEventView, WorkerAction};
    use realmhound_core::protocol::TextPacket;
    use realmhound_core::vault::AccountData;
    use realmhound_core::GameEvent;

    fn map_changed(max_realm_score: i32) -> GameEvent {
        map_changed_realm(max_realm_score, "NexusPortal.Mesa")
    }

    fn map_changed_realm(max_realm_score: i32, realm: &str) -> GameEvent {
        GameEvent::MapChanged {
            name: "Realm".to_string(),
            display_name: "Realm of the Mad God".to_string(),
            realm_name: realm.to_string(),
            fp: 1,
            current_realm_score: 0,
            max_realm_score,
            allows_api: true,
            is_dungeon: false,
            dungeon_modifiers: Vec::new(),
            dungeon_grade: None,
        }
    }

    fn keyper_taunt(text: &str) -> GameEvent {
        keyper_taunt_from("#The Keyper", text)
    }

    fn keyper_taunt_from(sender: &str, text: &str) -> GameEvent {
        GameEvent::TextReceived(TextPacket {
            name: sender.to_string(),
            object_id: 19246,
            num_stars: 0,
            bubble_time: 0,
            recipient: String::new(),
            text: text.to_string(),
            clean_text: text.to_string(),
            is_supporter: false,
            star_background: 0,
        })
    }

    /// Count emitted Keyper events by kind (towers vs Keyper spawn).
    fn keyper_events(processor: &PacketProcessor) -> (usize, usize) {
        use realmhound_core::keyper::{KEYPER_BOSS_ID, KEYPER_TOWER_SPRITE_ID};
        let mut towers = 0;
        let mut spawn = 0;
        for e in &processor.live_events.events {
            if let LiveEventView::BossCall { boss_id, .. } = e.event {
                if boss_id == KEYPER_TOWER_SPRITE_ID {
                    towers += 1;
                } else if boss_id == KEYPER_BOSS_ID {
                    spawn += 1;
                }
            }
        }
        (towers, spawn)
    }

    /// Enter a realm and move past the join-settle window so cues notify.
    fn enter_realm_settled(processor: &mut PacketProcessor) {
        processor.dispatch_event(map_changed(100));
        processor.realm_entered_at = Some(
            std::time::Instant::now() - (REALM_JOIN_SETTLE + std::time::Duration::from_secs(1)),
        );
    }

    #[test]
    fn boss_call_alert_dedupes_per_realm() {
        let mut processor = PacketProcessor::new_for_test(AccountData::new());
        processor.current_realm = Some("Mesa".to_string());
        assert!(processor.should_play_boss_call(1234, "Sphinx"));
        assert!(!processor.should_play_boss_call(1234, "Sphinx"));
        processor.current_realm = Some("Ocean".to_string());
        assert!(
            processor.should_play_boss_call(1234, "Sphinx"),
            "the same boss in another realm must alert"
        );
    }

    #[test]
    fn map_change_sets_dedup_realm_key() {
        let mut processor = PacketProcessor::new_for_test(AccountData::new());
        processor.dispatch_event(map_changed_realm(100, "NexusPortal.Mesa"));
        assert_eq!(processor.current_realm.as_deref(), Some("Mesa"));
        processor.dispatch_event(map_changed_realm(0, "Nexus"));
        assert_eq!(processor.current_realm, None);
    }

    #[test]
    fn live_event_window_records_keyper_cues() {
        let mut processor = PacketProcessor::new_for_test(AccountData::new());
        enter_realm_settled(&mut processor);
        processor.dispatch_event(keyper_taunt("Wha- Again? REALLY?!"));

        let window = processor.live_event_window();
        // Map transitions also record lifecycle entries; count only the call.
        let calls: Vec<_> = window
            .events
            .iter()
            .filter(|entry| {
                matches!(
                    entry.event,
                    crate::processing::contract::LiveEventView::BossCall { .. }
                )
            })
            .collect();
        assert_eq!(calls.len(), 1);
        match &calls[0].event {
            crate::processing::contract::LiveEventView::BossCall { boss_id, name, .. } => {
                assert_eq!(*boss_id, realmhound_core::keyper::KEYPER_BOSS_ID);
                let expected = realmhound_core::assets::get_asset_manager()
                    .object_name(realmhound_core::keyper::KEYPER_BOSS_ID)
                    .unwrap_or_else(|| "The Keyper".to_string());
                assert_eq!(name, &expected);
            }
            other => panic!("expected a boss call, got {other:?}"),
        }
        assert_eq!(processor.view_state().live_event_rev, window.rev);
    }

    #[test]
    fn boss_origin_survives_eviction_of_its_location_context() {
        let mut p = PacketProcessor::new_for_test(AccountData::new());
        p.record_feed_event(FeedContextEvent::ServerName("EUWest".into()));
        p.dispatch_event(map_changed_realm(100, "NexusPortal.Mesa"));
        p.realm_entered_at =
            Some(std::time::Instant::now() - REALM_JOIN_SETTLE - std::time::Duration::from_secs(1));
        p.dispatch_event(keyper_taunt("Wha- Again? REALLY?!"));
        for _ in 0..501 {
            p.dispatch_event(GameEvent::RealmScoreChanged { score: 50 });
        }
        assert!(!p
            .feed_context()
            .events
            .iter()
            .any(|entry| matches!(entry.event, FeedContextEvent::Location { .. })));
        let window = p.live_event_window();
        let call = window.events.iter().find_map(|entry| {
            if let crate::processing::contract::LiveEventView::BossCall {
                server_name,
                realm_name,
                ..
            } = &entry.event
            {
                Some((server_name.as_deref(), realm_name.as_deref()))
            } else {
                None
            }
        });
        assert_eq!(call, Some((Some("EUWest"), Some("Mesa"))));
    }

    #[test]
    fn live_event_window_keeps_the_whole_session() {
        let mut processor = PacketProcessor::new_for_test(AccountData::new());
        for i in 0..250 {
            processor.record_live_event(crate::processing::contract::LiveEventView::BossCall {
                boss_id: i,
                name: "Boss".to_string(),
                server_name: None,
                realm_name: None,
            });
        }
        let window = processor.live_event_window();
        assert_eq!(window.events.len(), 250);
        assert_eq!(window.events.first().map(|entry| entry.seq), Some(1));
        assert_eq!(window.events.last().map(|entry| entry.seq), Some(250));
        assert_eq!(processor.live_event_evictions(), 0);
    }

    #[test]
    fn callout_origin_tracks_the_last_transition() {
        let mut p = PacketProcessor::new_for_test(AccountData::new());
        p.dispatch_event(map_changed_realm(100, "NexusPortal.Mesa"));
        p.dispatch_event(GameEvent::MapChanged {
            name: "Snake Pit".to_string(),
            display_name: "Snake Pit".to_string(),
            realm_name: "NexusPortal.Mesa".to_string(),
            fp: 7,
            current_realm_score: 0,
            max_realm_score: 0,
            allows_api: true,
            is_dungeon: true,
            dungeon_modifiers: Vec::new(),
            dungeon_grade: None,
        });
        let (left_from_realm, left_from_hub, score) = p.callout_origin();
        assert!(left_from_realm, "dungeon entered from a realm");
        assert!(!left_from_hub);
        assert_eq!(score, Some(0), "realm score is remembered from the realm");

        // A hub entry names the Nexus instead.
        p.dispatch_event(GameEvent::MapChanged {
            name: "Nexus".to_string(),
            display_name: "Nexus".to_string(),
            realm_name: String::new(),
            fp: 8,
            current_realm_score: 0,
            max_realm_score: 0,
            allows_api: true,
            is_dungeon: false,
            dungeon_modifiers: Vec::new(),
            dungeon_grade: None,
        });
        p.dispatch_event(GameEvent::MapChanged {
            name: "Snake Pit".to_string(),
            display_name: "Snake Pit".to_string(),
            realm_name: String::new(),
            fp: 9,
            current_realm_score: 0,
            max_realm_score: 0,
            allows_api: true,
            is_dungeon: true,
            dungeon_modifiers: Vec::new(),
            dungeon_grade: None,
        });
        let (left_from_realm, left_from_hub, _) = p.callout_origin();
        assert!(!left_from_realm);
        assert!(left_from_hub, "dungeon opened in a hub");
    }

    #[test]
    fn feed_current_survives_eviction_and_preserves_server_overrides() {
        let mut p = PacketProcessor::new_for_test(AccountData::new());
        p.dispatch_event(map_changed_realm(100, "NexusPortal.Mesa"));
        p.dispatch_event(GameEvent::RealmScoreChanged { score: 40 });
        p.record_feed_event(FeedContextEvent::Location {
            display_name: "Snake Pit".into(),
            realm_name: "NexusPortal.Mesa".into(),
            current_realm_score: 0,
            max_realm_score: 0,
            is_dungeon: true,
        });
        assert_eq!(p.feed.current.realm_name.as_deref(), Some("Mesa"));
        assert_eq!(p.feed.current.realm_score, Some((40, 100)));
        assert!(p.feed.current.is_score_stale);
        p.record_feed_event(FeedContextEvent::ServerCommand {
            server: "EUWest".into(),
            realm: Some("Medusa".into()),
        });
        assert!(p.feed.current.realm_score.is_none());
        for _ in 0..501 {
            p.dispatch_event(GameEvent::RealmScoreChanged { score: 80 });
        }
        let feed = p.feed_context();
        assert!(feed.dropped_before_seq > 0);
        assert_eq!(feed.current.server_name.as_deref(), Some("EUWest"));
        assert_eq!(feed.current.realm_name.as_deref(), Some("Medusa"));
        assert!(feed.current.realm_score.is_none());
        p.dispatch_event(map_changed_realm(200, "NexusPortal.NewRealm"));
        assert_eq!(p.feed.current.realm_score, Some((0, 200)));
        p.record_feed_event(FeedContextEvent::ServerCommand {
            server: "EUWest".into(),
            realm: None,
        });
        assert!(p.feed.current.realm_name.is_none());
        assert!(p.feed.current.realm_score.is_none());
    }

    #[test]
    fn callout_uses_latest_score_and_preserves_nexus_parent_origin() {
        let mut p = PacketProcessor::new_for_test(AccountData::new());
        p.dispatch_event(map_changed_realm(100, "NexusPortal.Mesa"));
        p.dispatch_event(GameEvent::RealmScoreChanged { score: 74 });
        p.portal_spawns.insert(1, std::time::Instant::now());
        p.dispatch_event(GameEvent::PortalUsed { object_id: 1 });
        p.record_feed_event(FeedContextEvent::Location {
            display_name: "Snake Pit".into(),
            realm_name: "NexusPortal.Mesa".into(),
            current_realm_score: 0,
            max_realm_score: 0,
            is_dungeon: true,
        });
        let origin = p.feed.current.dungeon_origin.as_ref().unwrap();
        assert_eq!(origin.realm_score_percent, Some(74));
        assert!(!origin.entered_from_nexus);
        p.record_feed_event(FeedContextEvent::Location {
            display_name: "Snake Pit".into(),
            realm_name: "Nexus".into(),
            current_realm_score: 0,
            max_realm_score: 0,
            is_dungeon: true,
        });
        let origin = p.feed.current.dungeon_origin.as_ref().unwrap();
        assert!(origin.entered_from_nexus);
        assert!(origin.realm_score_percent.is_none());
        assert!(
            origin.portal_anchor.is_none(),
            "a portal anchor is consumed once"
        );
    }

    #[test]
    fn late_hub_connection_updates_the_stored_and_automatic_callout_origin() {
        let mut p = PacketProcessor::new_for_test(AccountData::new());
        let mut entered = map_changed_realm(0, "NexusPortal.Mesa");
        if let GameEvent::MapChanged {
            display_name,
            is_dungeon,
            ..
        } = &mut entered
        {
            *display_name = "Snake Pit".into();
            *is_dungeon = true;
        }
        p.dispatch_event(entered);
        p.actions.clear();
        p.record_feed_event(FeedContextEvent::ServerName("EUWest".into()));
        let stored = p
            .live_events
            .events
            .iter()
            .find_map(|entry| {
                if let crate::processing::contract::LiveEventView::Dungeon { origin, .. } =
                    &entry.event
                {
                    Some(origin)
                } else {
                    None
                }
            })
            .unwrap();
        assert!(stored.entered_from_nexus);
        assert_eq!(stored.server_name.as_deref(), Some("EUWest"));
        assert!(p.actions.iter().any(|action| matches!(action,
            WorkerAction::DungeonCallout { origin: Some(origin), .. } if origin.entered_from_nexus)));
    }

    #[test]
    fn feed_current_retains_castle_deadline_after_close_event_eviction() {
        let mut p = PacketProcessor::new_for_test(AccountData::new());
        p.dispatch_event(map_changed_realm(100, "NexusPortal.Mesa"));
        p.record_feed_event(FeedContextEvent::RealmClosed);
        let deadline = p.feed.current.castle_deadline.unwrap();
        for _ in 0..501 {
            p.dispatch_event(GameEvent::RealmScoreChanged { score: 100 });
        }
        let feed = p.feed_context();
        assert!(!feed
            .events
            .iter()
            .any(|e| matches!(e.event, FeedContextEvent::RealmClosed)));
        assert_eq!(feed.current.castle_deadline, Some(deadline));
        p.record_feed_event(FeedContextEvent::RealmClosed);
        assert_eq!(p.feed.current.castle_deadline, Some(deadline));
        p.dispatch_event(map_changed_realm(100, "NexusPortal.NewRealm"));
        assert!(p.feed.current.castle_deadline.is_none());
        assert!(!p.feed.current.realm_closed);
    }
    #[test]
    fn learned_event_mods_are_available_to_the_worker() {
        let mut p = PacketProcessor::new_for_test(AccountData::new());
        p.settings.write().unwrap().live_feed.learn_event_mods_runs = 2;
        p.remember_dungeon_mods("Snake Pit", &["m1".to_string()]);
        assert!(p.learned_event_mods("Snake Pit", true, 2).is_empty());
        p.remember_dungeon_mods("Snake Pit", &["m1".to_string()]);
        assert_eq!(
            p.learned_event_mods("Snake Pit", true, 2),
            vec!["m1".to_string()]
        );
        assert!(p.learned_event_mods("Snake Pit", true, 4).is_empty());
        assert!(p.learned_event_mods("Snake Pit", false, 2).is_empty());
    }

    #[test]
    fn learned_event_mods_clear_and_expire_worker_side() {
        let mut p = PacketProcessor::new_for_test(AccountData::new());
        let start = std::time::SystemTime::now();
        let expired = start
            + crate::panels::live_feed::EVENT_MOD_TAG_MAX_AGE
            + std::time::Duration::from_secs(1);
        for _ in 0..3 {
            p.remember_dungeon_mods_at("Snake Pit", &["m1".to_string()], start);
        }
        assert_eq!(
            p.learned_event_mods_at("Snake Pit", true, 3, start),
            vec!["m1".to_string()]
        );
        // Expiry is observed before any new dungeon entry clears the history.
        assert!(p
            .learned_event_mods_at("Snake Pit", true, 3, expired)
            .is_empty());
        p.remember_dungeon_mods_at("Snake Pit", &[], start + std::time::Duration::from_secs(1));
        assert!(p
            .learned_event_mods_at(
                "Snake Pit",
                true,
                3,
                start + std::time::Duration::from_secs(1)
            )
            .is_empty());
        p.remember_dungeon_mods_at(
            "Snake Pit",
            &["m1".to_string()],
            start + std::time::Duration::from_secs(2),
        );
        assert!(p
            .learned_event_mods_at(
                "Snake Pit",
                true,
                3,
                start + std::time::Duration::from_secs(2)
            )
            .is_empty());

        let mut q = PacketProcessor::new_for_test(AccountData::new());
        for _ in 0..3 {
            q.remember_dungeon_mods_at("Snake Pit", &["m1".to_string()], start);
        }
        assert_eq!(
            q.learned_event_mods_at("Snake Pit", true, 3, start),
            vec!["m1".to_string()]
        );
        assert!(q
            .learned_event_mods_at("Snake Pit", true, 3, expired)
            .is_empty());
        q.remember_dungeon_mods_at("Snake Pit", &["m1".to_string()], expired);
        assert!(q
            .learned_event_mods_at("Snake Pit", true, 3, expired)
            .is_empty());
    }

    #[test]
    fn feed_context_reconciles_event_mod_tags_with_current_settings() {
        let mut p = PacketProcessor::new_for_test(AccountData::new());
        let start = std::time::SystemTime::now();
        for _ in 0..3 {
            p.remember_dungeon_mods_at("Snake Pit", &["m1".to_string()], start);
        }
        let feed = p.feed_context();
        assert_eq!(
            feed.learned_event_tags
                .get("Snake Pit")
                .map(|tags| tags.iter().map(|tag| tag.token.clone()).collect::<Vec<_>>()),
            Some(vec!["m1".to_string()])
        );

        p.settings.write().unwrap().live_feed.learn_event_mods_runs = 4;
        let feed = p.feed_context();
        assert!(feed
            .learned_event_tags
            .get("Snake Pit")
            .is_none_or(Vec::is_empty));

        p.settings.write().unwrap().live_feed.learn_event_mods_runs = 2;
        let feed = p.feed_context();
        assert_eq!(
            feed.learned_event_tags
                .get("Snake Pit")
                .map(|tags| tags.iter().map(|tag| tag.token.clone()).collect::<Vec<_>>()),
            Some(vec!["m1".to_string()])
        );
    }

    #[test]
    fn feed_context_keeps_every_map_transition() {
        let mut p = PacketProcessor::new_for_test(AccountData::new());
        p.dispatch_event(map_changed(1));
        p.dispatch_event(map_changed(2));
        let locations: Vec<(u64, String)> = p
            .feed_context()
            .events
            .iter()
            .filter_map(|entry| match &entry.event {
                crate::processing::contract::FeedContextEvent::Location {
                    display_name, ..
                } => Some((entry.seq, display_name.clone())),
                _ => None,
            })
            .collect();
        assert_eq!(locations.len(), 2, "both transitions are kept");
        assert!(locations[0].0 < locations[1].0, "applied in observed order");
    }

    #[test]
    fn live_event_window_records_dust_full_transition() {
        use realmhound_core::dust::{DustAmounts, DustType};

        let mut processor = PacketProcessor::new_for_test(AccountData::new());
        processor.dispatch_event(GameEvent::DustUpdated {
            amounts: DustAmounts::new(),
            is_seasonal: false,
        });
        assert!(processor.live_event_window().events.is_empty());

        let mut full = DustAmounts::new();
        full.set(DustType::Green, 100, 100);
        processor.dispatch_event(GameEvent::DustUpdated {
            amounts: full,
            is_seasonal: false,
        });
        assert!(matches!(
            processor
                .live_event_window()
                .events
                .last()
                .map(|entry| &entry.event),
            Some(crate::processing::contract::LiveEventView::DustFull { .. })
        ));
    }

    #[test]
    fn live_event_window_records_exaltation_gains_with_baseline_and_cap() {
        use realmhound_core::api::{ClassExaltation, ExaltationStat};
        use realmhound_core::loot::class_ids;
        use realmhound_core::stream::ConnectionKey;

        let mut processor = PacketProcessor::new_for_test(AccountData::new());
        processor.session.connection.main_connection = Some(ConnectionKey {
            client_ip: std::net::Ipv4Addr::LOCALHOST,
            client_port: 12345,
            server_ip: std::net::Ipv4Addr::LOCALHOST,
            server_port: 2050,
        });
        processor.session.connection.pending_account_verification = false;

        // First packet with empty exaltation_stats establishes baseline and is suppressed.
        let initial = ClassExaltation {
            class_type: class_ids::KNIGHT,
            dexterity: 7,
            attack: 75,
            ..Default::default()
        };
        processor.dispatch_event(GameEvent::ExaltationUpdated {
            class_type: class_ids::KNIGHT,
            exaltation: initial.clone(),
        });
        assert!(processor.live_event_window().events.is_empty());

        // Gain on already-maxed stat (75 -> 76) is ignored, while DEX (7 -> 8) emits incremental +1.
        let updated = ClassExaltation {
            dexterity: 8,
            attack: 76,
            ..initial
        };
        processor.dispatch_event(GameEvent::ExaltationUpdated {
            class_type: class_ids::KNIGHT,
            exaltation: updated.clone(),
        });
        let window = processor.live_event_window();
        let events: Vec<_> = window.events.iter().map(|e| &e.event).collect();
        assert_eq!(events.len(), 1);
        assert!(matches!(
            events[0],
            crate::processing::contract::LiveEventView::Exaltation {
                class_type,
                stat: ExaltationStat::Dexterity,
                current: 8,
                delta: 1,
                is_milestone: false,
            } if *class_type == class_ids::KNIGHT
        ));

        // Crossing a tier boundary (8 -> 15) emits a milestone notification.
        let milestone = ClassExaltation {
            dexterity: 15,
            ..updated
        };
        processor.dispatch_event(GameEvent::ExaltationUpdated {
            class_type: class_ids::KNIGHT,
            exaltation: milestone,
        });
        assert!(matches!(
            processor
                .live_event_window()
                .events
                .last()
                .map(|entry| &entry.event),
            Some(crate::processing::contract::LiveEventView::Exaltation {
                class_type,
                stat: ExaltationStat::Dexterity,
                current: 15,
                delta: 7,
                is_milestone: true,
            }) if *class_type == class_ids::KNIGHT
        ));

        // Uncached class once baseline exists diffs against all-zeros.
        let rogue_first = ClassExaltation {
            class_type: class_ids::ROGUE,
            speed: 1,
            ..Default::default()
        };
        processor.dispatch_event(GameEvent::ExaltationUpdated {
            class_type: class_ids::ROGUE,
            exaltation: rogue_first,
        });
        assert!(matches!(
            processor
                .live_event_window()
                .events
                .last()
                .map(|entry| &entry.event),
            Some(crate::processing::contract::LiveEventView::Exaltation {
                class_type,
                stat: ExaltationStat::Speed,
                current: 1,
                delta: 1,
                is_milestone: false,
            }) if *class_type == class_ids::ROGUE
        ));
    }

    #[test]
    fn live_event_window_records_who_roster() {
        use realmhound_core::protocol::TextPacket;
        let mut processor = PacketProcessor::new_for_test(AccountData::new());
        processor.dispatch_event(GameEvent::TextReceived(TextPacket {
            name: String::new(),
            object_id: -1,
            num_stars: 0,
            bubble_time: 0,
            recipient: String::new(),
            text: "Players online (2): A, B".to_string(),
            clean_text: String::new(),
            is_supporter: false,
            star_background: 0,
        }));

        let window = processor.live_event_window();
        assert!(matches!(
            window.events.last().map(|entry| &entry.event),
            Some(crate::processing::contract::LiveEventView::WhoRoster { .. })
        ));
    }

    #[test]
    fn live_event_window_records_dungeon_entries() {
        let mut processor = PacketProcessor::new_for_test(AccountData::new());
        processor.dispatch_event(GameEvent::MapChanged {
            name: "Spider Den".to_string(),
            display_name: "Spider Den".to_string(),
            realm_name: "NexusPortal.Mesa".to_string(),
            fp: 123,
            current_realm_score: 0,
            max_realm_score: 0,
            allows_api: true,
            is_dungeon: true,
            dungeon_modifiers: vec!["CHEF".to_string()],
            dungeon_grade: Some("S".to_string()),
        });

        let window = processor.live_event_window();
        assert!(matches!(
            window.events.last().map(|entry| &entry.event),
            Some(crate::processing::contract::LiveEventView::Dungeon { .. })
        ));
    }

    #[test]
    fn live_event_window_records_warnings_and_dms() {
        use realmhound_core::protocol::TextPacket;

        let mut processor = PacketProcessor::new_for_test(AccountData::new());
        processor.dispatch_event(GameEvent::TextReceived(TextPacket {
            name: "Oryx the Mad God".to_string(),
            object_id: 0,
            num_stars: 0,
            bubble_time: 0,
            recipient: String::new(),
            text: "s.oryx_closed_realm".to_string(),
            clean_text: String::new(),
            is_supporter: false,
            star_background: 0,
        }));
        processor.dispatch_event(GameEvent::TextReceived(TextPacket {
            name: "Sender".to_string(),
            object_id: -1,
            num_stars: 0,
            bubble_time: 0,
            recipient: "Me".to_string(),
            text: "hello".to_string(),
            clean_text: "hello".to_string(),
            is_supporter: false,
            star_background: 0,
        }));

        let window = processor.live_event_window();
        assert_eq!(window.events.len(), 2);
        assert!(matches!(
            window.events[0].event,
            crate::processing::contract::LiveEventView::Warning { .. }
        ));
        assert!(matches!(
            window.events[1].event,
            crate::processing::contract::LiveEventView::Dm { .. }
        ));
    }

    #[test]
    fn keyper_spawn_taunt_notifies() {
        let mut processor = PacketProcessor::new_for_test(AccountData::new());
        enter_realm_settled(&mut processor);
        processor.dispatch_event(keyper_taunt(
            "Hands off those crystals! I need them to scrounge up more keys!",
        ));
        assert_eq!(keyper_events(&processor), (0, 1));
    }

    #[test]
    fn skeyper_reskin_taunt_notifies() {
        let mut processor = PacketProcessor::new_for_test(AccountData::new());
        enter_realm_settled(&mut processor);
        processor.dispatch_event(keyper_taunt_from("#The Skeyper", "Wha- Again? REALLY?!"));
        assert_eq!(keyper_events(&processor), (0, 1));
    }

    #[test]
    fn tower_respawn_taunt_notifies_once_until_keyper_spawns() {
        let mut processor = PacketProcessor::new_for_test(AccountData::new());
        enter_realm_settled(&mut processor);
        let taunt = "Ah, there we go! Let\u{2019}s see those lowlifes try to take down my crystals this time!";
        processor.dispatch_event(keyper_taunt(taunt));
        // Re-broadcast of the same tower cue is latched away.
        processor.dispatch_event(keyper_taunt(taunt));
        assert_eq!(keyper_events(&processor), (1, 0));

        // The Keyper spawning re-arms the tower latch for the next wave.
        processor.dispatch_event(keyper_taunt("Wha- Again? REALLY?!"));
        processor.dispatch_event(keyper_taunt(taunt));
        assert_eq!(keyper_events(&processor), (2, 1));
    }

    #[test]
    fn keyper_taunt_within_join_settle_is_suppressed() {
        let mut processor = PacketProcessor::new_for_test(AccountData::new());
        processor.dispatch_event(map_changed(100)); // just entered: gate armed
        processor.dispatch_event(keyper_taunt("Wha- Again? REALLY?!"));
        assert_eq!(keyper_events(&processor), (0, 0));
    }

    #[test]
    fn in_fight_banter_does_not_notify() {
        let mut processor = PacketProcessor::new_for_test(AccountData::new());
        enter_realm_settled(&mut processor);
        processor.dispatch_event(keyper_taunt("Ack, get away from me!"));
        assert_eq!(keyper_events(&processor), (0, 0));
    }

    #[test]
    fn different_realm_resets_tower_latch() {
        let mut processor = PacketProcessor::new_for_test(AccountData::new());
        enter_realm_settled(&mut processor);
        let taunt = "Ah, there we go! see my crystals";
        processor.dispatch_event(keyper_taunt(taunt));
        // Entering a genuinely different realm re-arms the latch.
        processor.dispatch_event(map_changed_realm(100, "NexusPortal.Other"));
        processor.realm_entered_at = Some(
            std::time::Instant::now() - (REALM_JOIN_SETTLE + std::time::Duration::from_secs(1)),
        );
        processor.dispatch_event(keyper_taunt(taunt));
        assert_eq!(keyper_events(&processor), (2, 0));
    }

    #[test]
    fn returning_to_same_realm_keeps_tower_latch() {
        let mut processor = PacketProcessor::new_for_test(AccountData::new());
        enter_realm_settled(&mut processor);
        let taunt = "Ah, there we go! see my crystals";
        processor.dispatch_event(keyper_taunt(taunt));
        // Duck out to a dungeon (max_realm_score == 0) then return to the SAME
        // realm: the still-active tower wave must not re-notify.
        processor.dispatch_event(map_changed_realm(0, "Snake Pit"));
        processor.dispatch_event(map_changed_realm(100, "NexusPortal.Mesa"));
        processor.realm_entered_at = Some(
            std::time::Instant::now() - (REALM_JOIN_SETTLE + std::time::Duration::from_secs(1)),
        );
        processor.dispatch_event(keyper_taunt(taunt));
        assert_eq!(keyper_events(&processor), (1, 0));
    }
}

#[cfg(test)]
mod key_pop_tests {
    use super::{extract_json_string_field, PacketProcessor};
    use crate::processing::contract::LiveEventView;
    use realmhound_core::vault::AccountData;
    use realmhound_core::GameEvent;

    #[test]
    fn extracts_player_field_from_notification_message() {
        let msg = r#"{"player":"Alice","dungeon":"Snake Pit"}"#;
        assert_eq!(
            extract_json_string_field(msg, "player").as_deref(),
            Some("Alice")
        );
    }

    #[test]
    fn extracts_player_field_with_whitespace_after_colon() {
        let msg = r#"{"player": "Bob"}"#;
        assert_eq!(
            extract_json_string_field(msg, "player").as_deref(),
            Some("Bob")
        );
    }

    #[test]
    fn returns_none_when_field_absent() {
        let msg = r#"{"dungeon":"Snake Pit"}"#;
        assert!(extract_json_string_field(msg, "player").is_none());
    }

    fn key_pops(processor: &PacketProcessor) -> usize {
        processor
            .live_events
            .events
            .iter()
            .filter(|e| matches!(e.event, LiveEventView::KeyPop { .. }))
            .count()
    }

    #[test]
    fn portal_open_with_player_emits_key_pop() {
        let mut processor = PacketProcessor::new_for_test(AccountData::new());
        processor.dispatch_event(GameEvent::PortalOpened {
            message: r#"{"player":"Carol"}"#.to_string(),
            picture_type: 0,
        });
        assert_eq!(
            key_pops(&processor),
            1,
            "a player-tagged portal open is a key pop"
        );
    }

    #[test]
    fn portal_open_without_player_is_ignored() {
        let mut processor = PacketProcessor::new_for_test(AccountData::new());
        processor.dispatch_event(GameEvent::PortalOpened {
            message: r#"{"dungeon":"Realm"}"#.to_string(),
            picture_type: 0,
        });
        assert_eq!(
            key_pops(&processor),
            0,
            "realm/other portal opens are not key pops"
        );
    }

    #[test]
    fn disabled_tier_suppresses_key_pop() {
        // Snake Pit (2.5) is an Adept dungeon; disabling that tier must drop
        // both the sound and the feed entry. picture_type 0 resolves to no
        // name, so drive classification through a known object id if assets are
        // present; otherwise this still exercises the None-tier (always allow)
        // path. We assert via the filter helper directly to stay asset-free.
        use realmhound_core::assets::{key_pop_tier, KeyPopTier};
        use realmhound_core::settings::KeyPopTierFilter;

        assert_eq!(key_pop_tier("Snake Pit Portal"), Some(KeyPopTier::Adept));

        let mut filter = KeyPopTierFilter::default();
        assert!(
            !filter.allows(Some(KeyPopTier::Adept)),
            "adept off by default"
        );
        assert!(
            filter.allows(Some(KeyPopTier::Expert)),
            "expert on by default"
        );
        filter.adept = true;
        assert!(filter.allows(Some(KeyPopTier::Adept)), "adept enabled");
        filter.adept = false;
        assert!(
            !filter.allows(Some(KeyPopTier::Adept)),
            "disabled tier is filtered"
        );
        assert!(filter.allows(None), "unknown dungeons always allowed");
    }
}

#[cfg(test)]
mod area_unlock_tests {
    use super::{parse_area_unlock, parse_area_unlock_json, AreaUnlockMsg, PacketProcessor};
    use crate::processing::contract::LiveEventView;
    use realmhound_core::thanks::AreaUnlockKind;
    use realmhound_core::vault::AccountData;

    #[test]
    fn area_unlock_window_preserves_kind_and_non_local_contributors() {
        let mut processor = PacketProcessor::new_for_test(AccountData::new());
        processor
            .settings
            .write()
            .unwrap()
            .live_feed
            .show_area_unlocks = true;
        processor.session.connection.detected_account_name = Some("Local".to_string());
        for popper in ["Alice", "Local"] {
            processor.apply_area_unlock(
                parse_area_unlock(&format!("Wine Cellar unlocked by {popper}")).unwrap(),
            );
        }
        processor.monument_poppers = [Some("Alice".to_string()), Some("Local".to_string()), None];
        processor.flush_monument_entry();

        let events = processor.live_event_window();
        assert_eq!(events.events.len(), 3);
        for (event, expected_kind, expected_thanks) in [
            (&events.events[0], AreaUnlockKind::Inc, vec![("", "Alice")]),
            (&events.events[1], AreaUnlockKind::Inc, Vec::new()),
            (
                &events.events[2],
                AreaUnlockKind::Runes,
                vec![("sword", "Alice")],
            ),
        ] {
            let LiveEventView::AreaUnlock {
                kind,
                contributions,
                thanks,
                ..
            } = &event.event
            else {
                panic!("expected area unlock");
            };
            assert_eq!(*kind, expected_kind);
            assert!(!contributions.is_empty());
            assert_eq!(
                thanks
                    .iter()
                    .map(|(rune, name)| (rune.as_str(), name.as_str()))
                    .collect::<Vec<_>>(),
                expected_thanks
            );
        }
    }

    #[test]
    fn parses_wine_cellar_single() {
        match parse_area_unlock("Wine Cellar unlocked by Pillar") {
            Some(AreaUnlockMsg::Single {
                kind,
                popper,
                title,
                ..
            }) => {
                assert_eq!(kind, AreaUnlockKind::Inc);
                assert_eq!(popper, "Pillar");
                assert_eq!(title, "Wine Cellar unlocked");
            }
            other => panic!("expected Single, got {other:?}"),
        }
    }

    #[test]
    fn parses_void_single() {
        match parse_area_unlock("The Void unlocked by Lovens") {
            Some(AreaUnlockMsg::Single { kind, popper, .. }) => {
                assert_eq!(kind, AreaUnlockKind::Vial);
                assert_eq!(popper, "Lovens");
            }
            other => panic!("expected Single, got {other:?}"),
        }
    }

    #[test]
    fn parses_each_monument() {
        for (name, idx) in [("Sword", 0usize), ("Shield", 1), ("Helmet", 2)] {
            let text = format!("The {name} Monument has been activated by Alice");
            match parse_area_unlock(&text) {
                Some(AreaUnlockMsg::Monument { index, popper }) => {
                    assert_eq!(index, idx, "{name} maps to index {idx}");
                    assert_eq!(popper, "Alice");
                }
                other => panic!("expected Monument, got {other:?}"),
            }
        }
    }

    #[test]
    fn ignores_unrelated_text() {
        assert!(parse_area_unlock("Alice has joined your guild").is_none());
        assert!(parse_area_unlock("The Shatters Monument is not a thing").is_none());
    }

    // --- ServerMessage notification path (the real carrier) ---

    #[test]
    fn parses_wine_cellar_notification() {
        let msg =
            r#"{"k":"s.dungeon_unlocked_by","t":{"name":"Wine Cellar","player":"Jeffryjhon",}}"#;
        match parse_area_unlock_json(msg) {
            Some(AreaUnlockMsg::Single {
                kind,
                popper,
                title,
                ..
            }) => {
                assert_eq!(kind, AreaUnlockKind::Inc);
                assert_eq!(popper, "Jeffryjhon");
                assert_eq!(title, "Wine Cellar unlocked");
            }
            other => panic!("expected Single, got {other:?}"),
        }
    }

    #[test]
    fn parses_void_notification() {
        let msg = r#"{"k":"s.dungeon_unlocked_by","t":{"name":"The Void","player":"Lovens",}}"#;
        match parse_area_unlock_json(msg) {
            Some(AreaUnlockMsg::Single { kind, popper, .. }) => {
                assert_eq!(kind, AreaUnlockKind::Vial);
                assert_eq!(popper, "Lovens");
            }
            other => panic!("expected Single, got {other:?}"),
        }
    }

    #[test]
    fn parses_each_monument_notification() {
        for (rune, idx) in [("Sword", 0usize), ("Shield", 1), ("Helmet", 2)] {
            let msg = format!(
                r#"{{"k":"s.something_by_player","t":{{"name":"The {rune} Monument has been activated","player":"MsXepher",}}}}"#
            );
            match parse_area_unlock_json(&msg) {
                Some(AreaUnlockMsg::Monument { index, popper }) => {
                    assert_eq!(index, idx, "{rune} maps to index {idx}");
                    assert_eq!(popper, "MsXepher");
                }
                other => panic!("expected Monument, got {other:?}"),
            }
        }
    }

    #[test]
    fn strips_player_discriminator_from_notification() {
        let msg = r#"{"k":"s.something_by_player","t":{"name":"The Sword Monument has been activated","player":"Tiffinia,1cf5",}}"#;
        match parse_area_unlock_json(msg) {
            Some(AreaUnlockMsg::Monument { index, popper }) => {
                assert_eq!(index, 0);
                assert_eq!(
                    popper, "Tiffinia",
                    "the ,<discriminator> suffix is stripped"
                );
            }
            other => panic!("expected Monument, got {other:?}"),
        }
    }

    #[test]
    fn ignores_unrelated_notification() {
        // A ServerMessage we don't care about must not be treated as an unlock.
        let msg = r#"{"k":"s.gift_chest","t":{"name":"giftChestOccupied","player":"Bob",}}"#;
        assert!(parse_area_unlock_json(msg).is_none());
        // Unknown dungeon name yields no pop.
        let msg = r#"{"k":"s.dungeon_unlocked_by","t":{"name":"Snake Pit","player":"Bob",}}"#;
        assert!(parse_area_unlock_json(msg).is_none());
    }
}

#[cfg(test)]
mod remote_death_tests {
    use super::parse_remote_death;

    #[test]
    fn parses_environmental_death() {
        let (name, killer) =
            parse_remote_death("", "Yumiho died at level 20, killed by Plagued Honey").unwrap();
        assert_eq!(name, "Yumiho");
        assert_eq!(killer, "Plagued Honey");
    }

    #[test]
    fn parses_boss_death_with_trailing_period() {
        let (name, killer) =
            parse_remote_death("", "Zannmp died at level 20, killed by Killer Bee Queen.").unwrap();
        assert_eq!(name, "Zannmp");
        assert_eq!(killer, "Killer Bee Queen");
    }

    #[test]
    fn parses_the_stringlist_key_the_server_actually_sends() {
        // `s.death` renders as "{player} died at level {level}, killed by {enemy}";
        // the packet carries the key plus its placeholders, not the sentence.
        let raw =
            r#"{"k":"s.death","t":{"player":"Pillar","level":"20","enemy":"Oryx the Mad God"},}"#;
        let (name, killer) = parse_remote_death("", raw).unwrap();
        assert_eq!(name, "Pillar");
        assert_eq!(killer, "Oryx the Mad God");
    }

    #[test]
    fn death_key_falls_back_to_the_packet_sender() {
        // Older/other payloads carry the victim in the packet name field, which
        // server messages prefix with '#'.
        let (name, killer) = parse_remote_death("#Pillar", r#"{"k":"s.death"}"#).unwrap();
        assert_eq!(name, "Pillar");
        assert_eq!(killer, "");
    }

    #[test]
    fn death_key_without_any_victim_is_ignored() {
        assert!(parse_remote_death("", r#"{"k":"s.death"}"#).is_none());
        assert!(parse_remote_death("#", r#"{"k":"s.death","t":{"level":"20"}}"#).is_none());
    }

    #[test]
    fn falls_back_to_sender_when_text_starts_with_died() {
        let (name, _killer) =
            parse_remote_death("Bob", "died at level 5, killed by a Spider").unwrap();
        assert_eq!(name, "Bob");
    }

    #[test]
    fn ignores_unrelated_text() {
        assert!(parse_remote_death("Alice", "Alice: hello there").is_none());
        assert!(parse_remote_death("", "Gained +109 Red Dust!").is_none());
    }
}

#[cfg(test)]
mod isolation_gate_tests {
    use super::{PacketProcessor, PendingCredential, IDENTITY_TIMEOUT_MS, PENDING_EVENT_CAP};
    use crate::processing::contract::{AccountOperationScope, ControlMsg, WorkerAction};
    use realmhound_core::account::{AccountId, AccountKey};
    use realmhound_core::protocol::data::{
        ObjectData, ObjectStatusData, StatData, StatType, WorldPosData,
    };
    use realmhound_core::protocol::packets::UpdatePacket;
    use realmhound_core::session::MainAccountStatus;
    use realmhound_core::stream::ConnectionKey;
    use realmhound_core::vault::AccountData;
    use realmhound_core::GameEvent;
    use std::net::Ipv4Addr;

    fn string_stat(stat_type: StatType, value: &str) -> StatData {
        StatData {
            stat_type_id: 0,
            stat_type,
            stat_value: 0,
            stat_value_two: 0,
            string_stat_value: Some(value.to_string()),
        }
    }

    /// An `Update` whose player object carries the given account id + name.
    fn identity_update(player_id: i32, account_id: &str, name: &str) -> GameEvent {
        let obj = ObjectData {
            object_type: 0,
            status: ObjectStatusData {
                object_id: player_id,
                pos: WorldPosData { x: 0.0, y: 0.0 },
                stats: vec![
                    string_stat(StatType::AccountId, account_id),
                    string_stat(StatType::Name, name),
                ],
            },
        };
        GameEvent::UpdateReceived(
            UpdatePacket {
                pos: WorldPosData { x: 0.0, y: 0.0 },
                level_type: 0,
                tiles: Vec::new(),
                new_objects: vec![obj],
                drops: Vec::new(),
            },
            0,
        )
    }

    #[test]
    fn party_member_cosmetics_come_from_world_updates() {
        let mut p = PacketProcessor::new_for_test(AccountData::new());
        p.party
            .members
            .push(crate::processing::contract::PartyMemberView {
                player_id: 5,
                name: "Ally".to_string(),
                is_leader: false,
                class_id: None,
                skin_id: 0,
                tex1: 0,
                tex2: 0,
                guild: None,
            });
        let obj = ObjectData {
            object_type: 768,
            status: ObjectStatusData {
                object_id: 1,
                pos: WorldPosData { x: 0.0, y: 0.0 },
                stats: vec![
                    string_stat(StatType::Name, "Ally"),
                    string_stat(StatType::GuildName, "Guild"),
                    StatData {
                        stat_type_id: 0,
                        stat_type: StatType::SkinId,
                        stat_value: 42,
                        stat_value_two: 0,
                        string_stat_value: None,
                    },
                ],
            },
        };
        p.dispatch_event(GameEvent::UpdateReceived(
            UpdatePacket {
                pos: WorldPosData { x: 0.0, y: 0.0 },
                level_type: 0,
                tiles: Vec::new(),
                new_objects: vec![obj],
                drops: Vec::new(),
            },
            0,
        ));
        let member = &p.party_view().members[0];
        assert_eq!(member.class_id, Some(768));
        assert_eq!(member.skin_id, 42);
        assert_eq!(member.guild.as_deref(), Some("Guild"));
    }

    fn map_changed(name: &str) -> GameEvent {
        GameEvent::MapChanged {
            name: name.to_string(),
            display_name: name.to_string(),
            realm_name: String::new(),
            fp: 1,
            current_realm_score: 0,
            max_realm_score: 0,
            allows_api: true,
            is_dungeon: false,
            dungeon_modifiers: Vec::new(),
            dungeon_grade: None,
        }
    }

    fn map_broadcasts(p: &PacketProcessor) -> usize {
        p.dispatched_events
            .iter()
            .filter(|ev| matches!(ev, GameEvent::MapChanged { .. }))
            .count()
    }

    fn update_broadcasts(p: &PacketProcessor) -> usize {
        p.dispatched_events
            .iter()
            .filter(|ev| matches!(ev, GameEvent::UpdateReceived(..)))
            .count()
    }

    /// Puts the processor into the "known main, but current connection is
    /// tentative (unverified)" state -- exactly the window a mule's socket sits
    /// in each time it changes maps.
    fn tentative_with_saved_main(account_id: &str) -> PacketProcessor {
        let mut p = PacketProcessor::new_for_test(AccountData::new());
        p.session.connection.saved_account_id = Some(account_id.to_string());
        p.session.connection.main_connection = Some(ConnectionKey::new(
            Ipv4Addr::new(127, 0, 0, 1),
            1000,
            Ipv4Addr::new(127, 0, 0, 1),
            2050,
        ));
        p.session.connection.pending_account_verification = true;
        p.session.player.object_id = Some(1);
        p
    }

    fn disconnect_frame(port: u16, flags: u8) -> realmhound_core::capture::RawPacket {
        let mut data = vec![0; 40];
        data[0] = 0x45;
        data[2..4].copy_from_slice(&40u16.to_be_bytes());
        data[9] = 6;
        data[12..16].copy_from_slice(&[127, 0, 0, 1]);
        data[16..20].copy_from_slice(&[127, 0, 0, 1]);
        data[20..22].copy_from_slice(&port.to_be_bytes());
        data[22..24].copy_from_slice(&2050u16.to_be_bytes());
        data[32] = 0x50;
        data[33] = flags;
        realmhound_core::capture::RawPacket {
            timestamp: chrono::Utc::now(),
            packet_format: realmhound_core::capture::PacketFormat::RawIp,
            interface_id: 0,
            #[cfg(feature = "latency-diagnostics")]
            enqueued_at: None,
            data,
        }
    }

    #[test]
    fn main_connection_disconnect_publishes_a_paused_non_live_character() {
        for flags in [0x11, 0x14] {
            let mut p = tentative_with_saved_main("MAIN123");
            p.live_char_id = Some(7);
            p.session.player.loot_boost_secs = Some(600);
            p.session.map.name = Some("Mad Lab".to_string());
            let generation = p.view_state().char_view_gen;
            assert!(!p.view_state().map_pauses_boost_timers);

            p.process_available(vec![disconnect_frame(1000, flags)]);

            assert_eq!(p.live_char_id(), None);
            assert!(p.view_state().char_view_gen > generation);
            assert!(p.view_state().map_pauses_boost_timers);
            assert_eq!(p.view_state().loot_boost_secs, None);
            assert_eq!(
                p.session.connection.main_account_status,
                MainAccountStatus::Disconnected
            );
        }
    }

    #[test]
    fn secondary_connection_disconnect_keeps_the_live_countdown_running() {
        let mut p = tentative_with_saved_main("MAIN123");
        p.live_char_id = Some(7);
        p.session.player.loot_boost_secs = Some(600);
        p.session.map.name = Some("Mad Lab".to_string());

        p.process_available(vec![disconnect_frame(1001, 0x11)]);

        assert_eq!(p.live_char_id(), Some(7));
        assert!(!p.view_state().map_pauses_boost_timers);
        assert_eq!(p.view_state().loot_boost_secs, Some(600));
    }

    /// Build a RawIp IPv4/TCP frame from `127.0.0.1:port -> 127.0.0.1:2050`.
    fn tcp_frame_at(
        port: u16,
        seq: u32,
        flags: u8,
        payload: &[u8],
        timestamp: chrono::DateTime<chrono::Utc>,
    ) -> realmhound_core::capture::RawPacket {
        let total_len = (40 + payload.len()) as u16;
        let mut data = vec![0u8; total_len as usize];
        data[0] = 0x45;
        data[2..4].copy_from_slice(&total_len.to_be_bytes());
        data[8] = 64; // TTL
        data[9] = 6; // TCP
        data[12..16].copy_from_slice(&[127, 0, 0, 1]);
        data[16..20].copy_from_slice(&[127, 0, 0, 1]);
        data[20..22].copy_from_slice(&port.to_be_bytes());
        data[22..24].copy_from_slice(&2050u16.to_be_bytes());
        data[24..28].copy_from_slice(&seq.to_be_bytes());
        data[32] = 0x50;
        data[33] = flags;
        data[40..].copy_from_slice(payload);
        realmhound_core::capture::RawPacket {
            timestamp,
            packet_format: realmhound_core::capture::PacketFormat::RawIp,
            interface_id: 0,
            #[cfg(feature = "latency-diagnostics")]
            enqueued_at: None,
            data,
        }
    }

    /// Build a minimal valid encrypted RotMG HELLO wire packet.
    fn encoded_hello_wire() -> Vec<u8> {
        use realmhound_core::crypto::{RC4Cipher, RotmgKeys};
        use realmhound_core::protocol::PacketType;
        // Minimal HelloPacket body: build_version (len=0), game_id (i32=0),
        // access_token (len=0), key_time (i32=0), key (len=0), game_net (len=0)...
        // HelloPacket::deserialize reads strings/ints permissively; provide enough
        // zeroed fields for build_version, game_id, access_token, key_time, key.
        let mut plain = Vec::new();
        plain.extend_from_slice(&0u16.to_be_bytes()); // build_version ""
        plain.extend_from_slice(&0i32.to_be_bytes()); // game_id
        plain.extend_from_slice(&0u16.to_be_bytes()); // access_token ""
        plain.extend_from_slice(&0i32.to_be_bytes()); // key_time
        plain.extend_from_slice(&0u16.to_be_bytes()); // key []
        plain.extend_from_slice(&0u16.to_be_bytes()); // map_json ""
        plain.extend_from_slice(&0u16.to_be_bytes()); // entry_tag ""
        plain.extend_from_slice(&0u16.to_be_bytes()); // game_net ""
        plain.extend_from_slice(&0u16.to_be_bytes()); // game_net_user_id ""
        plain.extend_from_slice(&0u16.to_be_bytes()); // play_platform ""
        plain.extend_from_slice(&0u16.to_be_bytes()); // platform_token ""
        plain.extend_from_slice(&0u16.to_be_bytes()); // user_token ""
        plain.extend_from_slice(&0u16.to_be_bytes()); // client_token ""

        let total = (5 + plain.len()) as u32;
        let mut wire = Vec::with_capacity(total as usize);
        wire.extend_from_slice(&total.to_be_bytes());
        wire.push(PacketType::Hello.id());
        let mut cipher = RC4Cipher::new(RotmgKeys::OUTGOING);
        cipher.apply(&mut plain);
        wire.extend_from_slice(&plain);
        wire
    }

    #[test]
    fn stale_main_connection_releases_on_new_hello_after_silent_vpn_drop() {
        let t0 = chrono::Utc::now();
        let mut p = tentative_with_saved_main("MAIN123");
        // Main connection (port 1000) last received server traffic at t0, then
        // VPN dropped without FIN/RST.
        p.last_main_incoming_ts = Some(t0);

        // Outbound TCP retransmissions on the dead socket at t0+1.5s and t0+2.5s
        // must NOT refresh liveness.
        p.process_available(vec![
            tcp_frame_at(
                1000,
                500,
                0x18,
                &[1, 2, 3],
                t0 + chrono::Duration::milliseconds(1500),
            ),
            tcp_frame_at(
                1000,
                500,
                0x18,
                &[1, 2, 3],
                t0 + chrono::Duration::milliseconds(2500),
            ),
        ]);

        // At t0+3s, RotMG reconnects on a new socket (port 2000) and sends SYN + HELLO.
        let t1 = t0 + chrono::Duration::seconds(3);
        let hello = encoded_hello_wire();
        p.process_available(vec![
            tcp_frame_at(2000, 100, 0x02, &[], t1),
            tcp_frame_at(2000, 101, 0x18, &hello, t1),
        ]);

        // New socket took over main_connection instead of being ignored as a mule.
        assert_eq!(
            p.session.connection.main_connection.map(|k| k.client_port),
            Some(2000)
        );
        assert_eq!(p.reassembler.ignored_count(), 0);
    }

    #[test]
    fn active_main_connection_still_rejects_secondary_hello() {
        let t0 = chrono::Utc::now();
        let mut p = tentative_with_saved_main("MAIN123");
        // Main connection (port 1000) received server traffic just 500ms ago.
        p.last_main_incoming_ts = Some(t0);

        let t1 = t0 + chrono::Duration::milliseconds(500);
        let hello = encoded_hello_wire();
        p.process_available(vec![
            tcp_frame_at(2001, 100, 0x02, &[], t1),
            tcp_frame_at(2001, 101, 0x18, &hello, t1),
        ]);

        // Secondary socket is still rejected as a mule/alt while main is alive.
        assert_eq!(
            p.session.connection.main_connection.map(|k| k.client_port),
            Some(1000)
        );
        assert_eq!(p.reassembler.ignored_count(), 1);
    }

    /// A tentative connection's location must be buffered, not leaked to the UI.
    #[test]
    fn tentative_map_change_is_buffered_not_broadcast() {
        let mut p = tentative_with_saved_main("MAIN123");
        p.dispatch_event(map_changed("Mule Vault"));
        assert_eq!(
            map_broadcasts(&p),
            0,
            "mule location must not reach the toolbar"
        );
        assert!(
            !p.pending_events.is_empty(),
            "location is buffered pending verification"
        );
    }

    /// When the tentative connection verifies as the main, its buffered location
    /// replays so the real main's toolbar updates, and its name is committed.
    #[test]
    fn verifying_main_replays_buffered_location_and_name() {
        let mut p = tentative_with_saved_main("MAIN123");
        p.dispatch_event(map_changed("Main Nexus"));
        assert_eq!(map_broadcasts(&p), 0);

        p.dispatch_event(identity_update(1, "MAIN123", "MainToon"));

        assert!(p.session.connection.is_account_verified(), "main verified");
        assert_eq!(
            map_broadcasts(&p),
            1,
            "buffered main location replays to the toolbar"
        );
        assert_eq!(
            update_broadcasts(&p),
            1,
            "the verifying Update is re-dispatched so the main's own objects/loot are not lost"
        );
        assert!(p.pending_events.is_empty(), "buffer consumed on verify");
        assert_eq!(
            p.session.connection.detected_account_name.as_deref(),
            Some("MainToon"),
            "verified main's name is committed"
        );
    }

    /// A mismatching (mule) connection discards the buffered location and never
    /// leaks its name -- no toolbar or widget-bar flicker.
    #[test]
    fn mismatching_mule_discards_buffer_and_name() {
        let mut p = tentative_with_saved_main("MAIN123");
        p.dispatch_event(map_changed("Mule Vault"));

        p.dispatch_event(identity_update(1, "MULE999", "MuleToon"));

        assert_eq!(map_broadcasts(&p), 0, "mule location never broadcasts");
        assert_eq!(
            update_broadcasts(&p),
            0,
            "mule Update is never re-dispatched"
        );
        assert!(
            p.pending_events.is_empty(),
            "buffered mule location is discarded"
        );
        assert_eq!(
            p.session.connection.detected_account_name, None,
            "mule name never leaks to the widget bar"
        );
        assert!(
            p.session.connection.main_connection.is_none(),
            "mule connection is dropped as main"
        );
    }

    // --- Candidate lifecycle, identity, and scoped async completions ---

    fn main_conn() -> ConnectionKey {
        ConnectionKey::new(
            Ipv4Addr::new(127, 0, 0, 1),
            1000,
            Ipv4Addr::new(127, 0, 0, 1),
            2050,
        )
    }

    fn access_tokens(p: &PacketProcessor) -> Vec<String> {
        p.actions
            .iter()
            .filter_map(|a| match a {
                WorkerAction::AccessTokenCaptured(t) => Some(t.clone()),
                _ => None,
            })
            .collect()
    }

    fn scope(key: AccountKey, id: &AccountId, generation: u64) -> AccountOperationScope {
        AccountOperationScope {
            account_key: key,
            expected_account_id: id.clone(),
            generation,
        }
    }

    /// A verifying main replays its buffered events in arrival order.
    #[test]
    fn candidate_buffer_replays_in_order_on_verify() {
        let mut p = tentative_with_saved_main("MAIN123");
        p.dispatch_event(map_changed("First"));
        p.dispatch_event(map_changed("Second"));
        p.dispatch_event(map_changed("Third"));
        assert_eq!(p.pending_events.len(), 3);

        p.dispatch_event(identity_update(1, "MAIN123", "MainToon"));

        let names: Vec<String> = p
            .dispatched_events
            .iter()
            .filter_map(|ev| match ev {
                GameEvent::MapChanged { name, .. } => Some(name.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(names, vec!["First", "Second", "Third"]);
        assert!(p.pending_events.is_empty());
    }

    /// Overflow drops the whole candidate and frees the slot without ignoring the
    /// socket, so a slow-but-legitimate main can still recover on its next HELLO.
    #[test]
    fn candidate_overflow_discards_whole_candidate_and_frees_slot() {
        let mut p = tentative_with_saved_main("MAIN123");
        p.pending_credential = Some(PendingCredential {
            connection: main_conn(),
            token: "tok".into(),
            captured_at: chrono::Utc::now(),
        });
        for _ in 0..PENDING_EVENT_CAP {
            p.dispatch_event(map_changed("Buffered"));
        }
        assert_eq!(p.pending_events.len(), PENDING_EVENT_CAP);

        p.dispatch_event(map_changed("Overflow"));

        assert!(
            p.pending_events.is_empty(),
            "whole candidate dropped, no partial replay"
        );
        assert!(p.pending_credential.is_none(), "captured token dropped");
        assert!(
            p.session.connection.main_connection.is_none(),
            "main slot freed for retry"
        );
        assert_eq!(
            p.session.connection.main_account_status,
            MainAccountStatus::WaitingForConnection
        );
        assert!(
            p.party_view().members.is_empty(),
            "overflow is not a positive mismatch"
        );
        assert!(access_tokens(&p).is_empty(), "no token leaked");
    }

    /// A candidate that never identifies itself is discarded after the timeout.
    #[test]
    fn identity_timeout_discards_unverified_candidate() {
        let mut p = tentative_with_saved_main("MAIN123");
        p.session.connection.candidate_since_ms = Some(1_000);
        p.pending_credential = Some(PendingCredential {
            connection: main_conn(),
            token: "tok".into(),
            captured_at: chrono::Utc::now(),
        });
        p.dispatch_event(map_changed("Buffered"));

        assert!(
            !p.check_identity_timeout(1_000 + IDENTITY_TIMEOUT_MS - 1),
            "not yet expired"
        );
        assert_eq!(p.pending_events.len(), 1);

        assert!(
            p.check_identity_timeout(1_000 + IDENTITY_TIMEOUT_MS),
            "expired"
        );
        assert!(p.pending_events.is_empty());
        assert!(p.pending_credential.is_none());
        assert!(p.session.connection.main_connection.is_none());
    }

    /// A verified main is never timed out, even with a stale candidate timer.
    #[test]
    fn verified_main_never_times_out() {
        let mut p = tentative_with_saved_main("MAIN123");
        p.dispatch_event(identity_update(1, "MAIN123", "MainToon"));
        assert!(p.session.connection.is_account_verified());

        p.session.connection.candidate_since_ms = Some(0);
        assert!(!p.check_identity_timeout(i64::MAX / 2));
        assert!(p.session.connection.is_account_verified());
    }

    /// A token captured from a candidate that turns out to be a mule is dropped
    /// and never released to the UI.
    #[test]
    fn captured_token_is_dropped_when_candidate_mismatches() {
        let mut p = tentative_with_saved_main("MAIN123");
        p.pending_credential = Some(PendingCredential {
            connection: main_conn(),
            token: "mule-tok".into(),
            captured_at: chrono::Utc::now(),
        });

        p.dispatch_event(identity_update(1, "MULE999", "MuleToon"));

        assert!(
            p.pending_credential.is_none(),
            "foreign candidate's token dropped"
        );
        assert!(
            access_tokens(&p).is_empty(),
            "mule token never released to the UI"
        );
    }

    /// A captured token is only released once its candidate verifies as the main.
    #[test]
    fn captured_token_is_released_only_after_verification() {
        let mut p = tentative_with_saved_main("MAIN123");
        p.pending_credential = Some(PendingCredential {
            connection: main_conn(),
            token: "main-tok".into(),
            captured_at: chrono::Utc::now(),
        });

        p.dispatch_event(map_changed("Nexus"));
        assert!(
            access_tokens(&p).is_empty(),
            "token withheld while unverified"
        );

        p.dispatch_event(identity_update(1, "MAIN123", "MainToon"));
        assert_eq!(access_tokens(&p), vec!["main-tok".to_string()]);
        assert!(p.pending_credential.is_none());
    }

    #[test]
    fn quest_view_tracks_fetch_and_redeem() {
        use realmhound_core::protocol::data::QuestData;
        use realmhound_core::protocol::QuestFetchResponsePacket;

        let mut p = PacketProcessor::new_for_test(AccountData::new());
        p.dispatch_event(GameEvent::QuestsReceived(QuestFetchResponsePacket {
            quests: vec![QuestData {
                id: "q1".to_string(),
                name: "Quest".to_string(),
                description: String::new(),
                expiration: String::new(),
                category: 0,
                unknown_int: 0,
                requirements: Vec::new(),
                rewards: Vec::new(),
                completed: false,
                item_of_choice: false,
                repeatable: false,
            }],
            next_refresh_price: 50,
            unknown: 0,
        }));
        assert!(p.quest_view().is_some());
        let rev = p.view_state().quest_rev;

        p.dispatch_event(GameEvent::QuestRedeemAttempted {
            quest_id: "q1".to_string(),
        });
        p.dispatch_event(GameEvent::QuestRedeemResult { ok: true });

        let view = p.quest_view().expect("quests published");
        assert!(view.packet.quests[0].completed);
        assert!(view.rev > rev);
    }

    #[test]
    fn encounter_set_tracks_add_remove_and_clear() {
        let mut p = PacketProcessor::new_for_test(AccountData::new());
        p.add_encounter(1, 100, "Boss".to_string());
        p.add_encounter(1, 100, "Boss".to_string());
        assert_eq!(p.encounter_set().encounters.len(), 1);

        let rev = p.encounter_set().rev;
        p.remove_encounter(1);
        assert!(p.encounter_set().encounters.is_empty());
        assert!(p.encounter_set().rev > rev);

        p.add_encounter(2, 200, "Other".to_string());
        p.clear_encounters();
        assert!(p.encounter_set().encounters.is_empty());
    }

    #[test]
    fn party_view_tracks_join_leave_and_clear() {
        use realmhound_core::protocol::data::PartyPlayerData;
        use realmhound_core::protocol::{
            IncomingPartyMemberInfoPacket, PartyMemberAddedPacket, TextPacket,
        };

        let mut p = PacketProcessor::new_for_test(AccountData::new());
        p.dispatch_event(GameEvent::PartyListReceived(
            IncomingPartyMemberInfoPacket {
                party_id: 1,
                leader_id: 10,
                max_size: 6,
                party_players: vec![
                    PartyPlayerData {
                        id: 10,
                        name: "Leader".to_string(),
                        object_id: 0,
                        unknown: 0,
                    },
                    PartyPlayerData {
                        id: 11,
                        name: "Member".to_string(),
                        object_id: 0,
                        unknown: 0,
                    },
                ],
                description: "Party".to_string(),
                unknown_trailing: None,
            },
        ));
        let listed = p.party_view();
        assert_eq!(listed.members.len(), 2);
        assert!(listed
            .members
            .iter()
            .find(|member| member.name == "Leader")
            .is_some_and(|member| member.is_leader));

        p.dispatch_event(GameEvent::PartyMemberJoined(PartyMemberAddedPacket {
            player_id: 12,
            name: "Joined".to_string(),
            class_id: 0,
            skin_id: 0,
        }));
        assert_eq!(p.party_view().members.len(), 3);

        p.dispatch_event(GameEvent::PartyActionReceived {
            player_id: 11,
            action_id: 6,
        });
        assert_eq!(p.party_view().members.len(), 2);

        p.dispatch_event(GameEvent::TextReceived(TextPacket {
            name: "Joined".to_string(),
            object_id: 0,
            num_stars: 0,
            bubble_time: 0,
            recipient: String::new(),
            text: "Joined has left the party".to_string(),
            clean_text: String::new(),
            is_supporter: false,
            star_background: 0,
        }));
        assert_eq!(p.party_view().members.len(), 1);

        p.clear_party();
        assert!(p.party_view().members.is_empty());
    }

    #[test]
    fn released_token_preserves_capture_time_and_binding() {
        let mut p = tentative_with_saved_main("MAIN123");
        p.set_selected_scope(AccountKey::generate(), AccountId::new("MAIN123").unwrap());
        let captured_at = chrono::Utc::now() - chrono::Duration::hours(1);
        p.pending_credential = Some(PendingCredential {
            connection: main_conn(),
            token: "main-tok".into(),
            captured_at,
        });

        p.dispatch_event(identity_update(1, "MAIN123", "MainToon"));

        let token = p.token_state().expect("token released");
        assert_eq!(token.token, "main-tok");
        assert_eq!(token.captured_at, captured_at);
        assert_eq!(token.account_id.as_str(), "MAIN123");
        assert_eq!(p.view_state().token_gen, 1);
    }

    #[test]
    fn recaptured_identical_token_keeps_its_original_age() {
        let mut p = tentative_with_saved_main("MAIN123");
        p.set_selected_scope(AccountKey::generate(), AccountId::new("MAIN123").unwrap());
        let captured_at = chrono::Utc::now() - chrono::Duration::hours(1);
        p.pending_credential = Some(PendingCredential {
            connection: main_conn(),
            token: "main-tok".into(),
            captured_at,
        });
        p.dispatch_event(identity_update(1, "MAIN123", "MainToon"));
        assert_eq!(p.view_state().token_gen, 1);

        // The same token on a later HELLO (map change): a fresh capture time must
        // not make the token look newly issued.
        p.pending_credential = Some(PendingCredential {
            connection: main_conn(),
            token: "main-tok".into(),
            captured_at: chrono::Utc::now(),
        });
        p.dispatch_event(identity_update(1, "MAIN123", "MainToon"));

        let token = p.token_state().expect("token kept");
        assert_eq!(token.captured_at, captured_at);
        assert_eq!(p.view_state().token_gen, 1);
    }

    /// After a restart selecting a new main, an old (now-foreign) account that is
    /// still connected is treated as a mismatch and never mutates state.
    #[test]
    fn previously_selected_account_is_ignored_after_selection_change() {
        let mut p = tentative_with_saved_main("NEWMAIN");
        p.dispatch_event(map_changed("Old Account Nexus"));

        p.dispatch_event(identity_update(1, "OLDMAIN", "OldToon"));

        assert!(
            p.session.connection.main_connection.is_none(),
            "old account rejected as main"
        );
        assert_eq!(p.session.connection.detected_account_name, None);
        assert!(p.pending_events.is_empty());
    }

    /// Out-of-order same-account mission completions apply newest-first only.
    #[test]
    fn mission_completions_apply_in_generation_order() {
        let key = AccountKey::generate();
        let id = AccountId::new("MAIN123").unwrap();
        let mut p = PacketProcessor::new_for_test(AccountData::new());
        p.set_selected_scope(key, id.clone());

        p.apply_control(ControlMsg::ApplyMissionData {
            defs: None,
            progress: None,
            scope: scope(key, &id, 2),
        });
        assert_eq!(p.last_mission_gen, 2);

        p.apply_control(ControlMsg::ApplyMissionData {
            defs: None,
            progress: None,
            scope: scope(key, &id, 1),
        });
        assert_eq!(p.last_mission_gen, 2, "older generation rejected");

        p.apply_control(ControlMsg::ApplyMissionData {
            defs: None,
            progress: None,
            scope: scope(key, &id, 3),
        });
        assert_eq!(p.last_mission_gen, 3, "newer generation applied");
    }

    /// A completion whose scope names a different account (key or server id) is
    /// rejected without touching account-scoped state.
    #[test]
    fn non_selected_account_completion_is_rejected() {
        let key = AccountKey::generate();
        let id = AccountId::new("MAIN123").unwrap();
        let mut p = PacketProcessor::new_for_test(AccountData::new());
        p.set_selected_scope(key, id.clone());

        let other_key = AccountKey::generate();
        p.apply_control(ControlMsg::ApplyMissionData {
            defs: None,
            progress: None,
            scope: scope(other_key, &id, 5),
        });
        assert_eq!(p.last_mission_gen, 0, "foreign account key rejected");

        let other_id = AccountId::new("MULE999").unwrap();
        p.apply_control(ControlMsg::ApplyMissionData {
            defs: None,
            progress: None,
            scope: scope(key, &other_id, 5),
        });
        assert_eq!(p.last_mission_gen, 0, "foreign server id rejected");
    }

    /// char/list is authoritative for the wardrobe (skins + emotes) and the
    /// regular forge list, while unlocks learned live (pet skins, the seasonal
    /// forge list, which char/list does not carry) and the pet-skin endpoint's
    /// list survive the refresh.
    #[test]
    fn api_account_data_merges_the_unlock_lists() {
        let key = AccountKey::generate();
        let id = AccountId::new("MAIN123").unwrap();
        let mut p = PacketProcessor::new_for_test(AccountData::new());
        p.set_selected_scope(key, id.clone());
        // Learned live before the API refresh: a pet skin unlock and the
        // seasonal forge list.
        p.account_data.owned_wardrobe_ids = std::sync::Arc::new(vec![606]);
        p.account_data.unlocked_blueprints_seasonal = std::sync::Arc::new(vec![8386]);

        let data = realmhound_core::api::AccountData {
            account_id: Some("MAIN123".into()),
            owned_skin_ids: vec![872, 9012],
            owned_emote_ids: vec![49678],
            owned_pet_skin_ids: vec![30445, 24724],
            regular_forge_blueprints: vec![8386, 4333],
            ..Default::default()
        };
        p.apply_control(ControlMsg::ApplyApiAccountData(data, scope(key, &id, 1)));

        assert_eq!(
            *p.account_data.owned_wardrobe_ids,
            vec![606, 872, 9012, 24724, 30445, 49678],
            "char/list ids and the pet-skin list merge with the live pet-skin unlock"
        );
        assert_eq!(
            *p.account_data.unlocked_blueprints_regular,
            vec![8386, 4333]
        );
        assert_eq!(
            *p.account_data.unlocked_blueprints_seasonal,
            vec![8386],
            "char/list has no seasonal list, so it must not clear one"
        );
    }

    /// A deactivation is only ever reported by the character list, and the live
    /// character was skipped entirely by it, so a ritual switched off in-game stuck
    /// on that character until logout -- the stuck "[RITUAL] live" state the
    /// reset introduced. The list may clear the live character (it may not set it: the live
    /// `BloodRitual` stat is fresher for that).
    #[test]
    fn api_account_data_clears_a_deactivated_live_blood_ritual() {
        use realmhound_core::api::blood_ritual::BloodRitualDef;
        use realmhound_core::api::RealmCharacter;

        const CURRENT: &str = "5027802235043840";

        let key = AccountKey::generate();
        let id = AccountId::new("MAIN123").unwrap();
        let mut p = PacketProcessor::new_for_test(AccountData::new());
        p.set_selected_scope(key, id.clone());
        p.account_data
            .characters_mut()
            .set_blood_ritual_defs(vec![BloodRitualDef {
                id: CURRENT.to_string(),
                tier: 1,
                hp_mult: 0.8,
                damage_mult: 1.24,
                loot_pct: 25.0,
            }]);
        // Live, ritual active.
        p.live_char_id = Some(1);
        assert!(p
            .account_data
            .characters_mut()
            .set_blood_ritual_for_char(Some(1), CURRENT));
        assert!(p.account_data.characters.blood_ritual_for_char(1).is_some());

        // The list reports the tag as absent: the character deactivated it.
        let data = realmhound_core::api::AccountData {
            account_id: Some("MAIN123".into()),
            characters: vec![RealmCharacter {
                char_id: 1,
                blood_ritual_id: None,
                ..Default::default()
            }],
            ..Default::default()
        };
        p.apply_control(ControlMsg::ApplyApiAccountData(data, scope(key, &id, 1)));

        assert!(
            p.account_data.characters.blood_ritual_for_char(1).is_none(),
            "the list clears a ritual the live character switched off"
        );
    }

    /// An older HTTP refresh must not revoke a ritual the live stat observed
    /// after the request started; the live stat is the fresher source.
    #[test]
    fn api_account_data_does_not_revoke_a_newer_live_blood_ritual() {
        use realmhound_core::api::blood_ritual::BloodRitualDef;
        use realmhound_core::api::RealmCharacter;

        const CURRENT: &str = "5027802235043840";
        let key = AccountKey::generate();
        let id = AccountId::new("MAIN123").unwrap();
        let mut p = PacketProcessor::new_for_test(AccountData::new());
        p.set_selected_scope(key, id.clone());
        p.account_data
            .characters_mut()
            .set_blood_ritual_defs(vec![BloodRitualDef {
                id: CURRENT.to_string(),
                tier: 1,
                hp_mult: 0.8,
                damage_mult: 1.24,
                loot_pct: 25.0,
            }]);
        p.live_char_id = Some(1);
        p.apply_blood_ritual_stat(CURRENT, false, 100);
        assert!(p.account_data.characters.blood_ritual_for_char(1).is_some());

        // The list response started before that activation and arrived after it.
        let data = realmhound_core::api::AccountData {
            account_id: Some("MAIN123".into()),
            characters: vec![RealmCharacter {
                char_id: 1,
                blood_ritual_id: None,
                ..Default::default()
            }],
            ..Default::default()
        };
        p.apply_control(ControlMsg::ApplyApiAccountData(data, scope(key, &id, 1)));

        assert!(
            p.account_data.characters.blood_ritual_for_char(1).is_some(),
            "a live observation outranks an older list refresh"
        );
    }

    /// The character list is what makes the Blood Ritual known for characters
    /// that are not the live one -- the live status only ever describes the
    /// character being played. The list can lag behind that status, so
    /// the live character must be left to its own `BloodRitual` stat.
    #[test]
    fn api_account_data_seeds_blood_ritual_for_non_live_characters() {
        use realmhound_core::api::blood_ritual::BloodRitualDef;
        use realmhound_core::api::RealmCharacter;

        /// The tier the current feed defines (Halloween 2026 tier 1).
        const CURRENT: &str = "5027802235043840";
        /// An id from an earlier event that the current feed does not define.
        const STALE: &str = "5704571108229120";

        let key = AccountKey::generate();
        let id = AccountId::new("MAIN123").unwrap();
        let mut p = PacketProcessor::new_for_test(AccountData::new());
        p.set_selected_scope(key, id.clone());
        p.account_data
            .characters_mut()
            .set_blood_ritual_defs(vec![BloodRitualDef {
                id: CURRENT.to_string(),
                tier: 1,
                hp_mult: 0.8,
                damage_mult: 1.24,
                loot_pct: 25.0,
            }]);
        // Detected live for the character being played.
        p.live_char_id = Some(1);
        assert!(p
            .account_data
            .characters_mut()
            .set_blood_ritual_for_char(Some(1), CURRENT));

        let data = realmhound_core::api::AccountData {
            account_id: Some("MAIN123".into()),
            characters: vec![
                RealmCharacter {
                    char_id: 1,
                    blood_ritual_id: Some(STALE.into()),
                    ..Default::default()
                },
                RealmCharacter {
                    char_id: 2,
                    blood_ritual_id: Some(CURRENT.into()),
                    ..Default::default()
                },
                RealmCharacter {
                    char_id: 3,
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        p.apply_control(ControlMsg::ApplyApiAccountData(data, scope(key, &id, 1)));

        assert_eq!(
            p.account_data
                .characters
                .blood_ritual_for_char(1)
                .map(|d| d.tier),
            Some(1),
            "the live character keeps what its own stat reported"
        );
        assert_eq!(
            p.account_data
                .characters
                .blood_ritual_for_char(2)
                .map(|d| d.tier),
            Some(1),
            "a character that is not live is known from the character list"
        );
        assert!(
            p.account_data.characters.blood_ritual_for_char(3).is_none(),
            "a character without the tag has no ritual"
        );
    }

    /// The Crucible marker comes from the live CRUCIBLE stat and from nowhere else:
    /// the character list's own flag is stale (it claims crucible on non-seasonal
    /// characters), and a Refresh must never revoke a marker the live
    /// stat set. Crucible runs on non-seasonal characters too, so clearing on
    /// `!seasonal` wiped a real marker every time the account data refreshed, which
    /// is what made the Character card pill vanish on Refresh.
    #[test]
    fn api_account_data_keeps_a_live_crucible_marker_on_a_regular_character() {
        use realmhound_core::api::RealmCharacter;
        use realmhound_core::vault::CachedCharacter;

        let key = AccountKey::generate();
        let id = AccountId::new("MAIN123").unwrap();
        let mut p = PacketProcessor::new_for_test(AccountData::new());
        p.set_selected_scope(key, id.clone());
        p.account_data.characters_mut().crucible_migrated = true;

        // Both live-detected: one on a regular character, one seasonal.
        for char_id in [1, 2] {
            let mut c = CachedCharacter {
                char_id,
                ..Default::default()
            };
            c.crucible_active = true;
            p.account_data.characters_mut().characters.push(c);
        }

        // The list reports nothing about the crucible for either of them; its own
        // flag (which it does carry) is not trusted in either direction.
        let data = realmhound_core::api::AccountData {
            account_id: Some("MAIN123".into()),
            characters: vec![
                RealmCharacter {
                    char_id: 1,
                    seasonal: false,
                    crucible_active: false,
                    ..Default::default()
                },
                RealmCharacter {
                    char_id: 2,
                    seasonal: true,
                    crucible_active: true,
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        p.apply_control(ControlMsg::ApplyApiAccountData(data, scope(key, &id, 1)));

        assert!(
            p.account_data
                .characters
                .find_character(1)
                .unwrap()
                .crucible_active,
            "a Refresh keeps the marker the live stat reported, seasonal or not"
        );
        assert!(
            p.account_data
                .characters
                .find_character(2)
                .unwrap()
                .crucible_active,
            "a seasonal character keeps the flag the live stat gave it"
        );
    }

    /// The live `BloodRitual` stat is the only live source for the ritual, and the
    /// two ways it arrives mean different things. A `NewTick` delta is the server
    /// saying the stat changed, so an empty delta is a deactivation and the pill
    /// must go immediately. A spawn snapshot is re-sent empty on *every* zone
    /// change even while a ritual is active, and the game follows it with the real
    /// id within milliseconds when one is: only silence past the settle window means
    /// "none". Reading the empty spawn as a deactivation made the pill, the
    /// attribute brackets and the Bonuses line flash on every portal; ignoring
    /// the empty delta left a ritual switched off in-game stuck until Refresh.
    #[test]
    fn blood_ritual_stat_deactivation_clears_and_zone_changes_do_not() {
        use realmhound_core::api::blood_ritual::BloodRitualDef;
        use realmhound_core::vault::CachedCharacter;

        const CURRENT: &str = "5027802235043840";

        let key = AccountKey::generate();
        let id = AccountId::new("MAIN123").unwrap();
        let mut p = PacketProcessor::new_for_test(AccountData::new());
        p.set_selected_scope(key, id.clone());
        p.account_data
            .characters_mut()
            .set_blood_ritual_defs(vec![BloodRitualDef {
                id: CURRENT.to_string(),
                tier: 1,
                hp_mult: 0.8,
                damage_mult: 1.24,
                loot_pct: 25.0,
            }]);
        p.live_char_id = Some(2487);
        p.account_data
            .characters_mut()
            .characters
            .push(CachedCharacter {
                char_id: 2487,
                ..Default::default()
            });

        // Ritual active, then a zone change: the spawn snapshot is empty, the id
        // follows 80 ms later. The marker must survive both.
        p.apply_blood_ritual_stat(CURRENT, false, 1_000);
        assert!(p
            .account_data
            .characters
            .blood_ritual_for_char(2487)
            .is_some());
        p.apply_blood_ritual_stat("", true, 2_000);
        p.settle_blood_ritual(2_100);
        assert!(
            p.account_data
                .characters
                .blood_ritual_for_char(2487)
                .is_some(),
            "an empty spawn inside the settle window is not a deactivation"
        );
        p.apply_blood_ritual_stat(CURRENT, false, 2_080);
        p.settle_blood_ritual(9_999);
        assert!(
            p.account_data
                .characters
                .blood_ritual_for_char(2487)
                .is_some(),
            "the id that follows the empty spawn cancels the pending clear"
        );

        // Switched off in game: the stat delta comes back empty.
        p.apply_blood_ritual_stat("", false, 3_000);
        assert!(
            p.account_data
                .characters
                .blood_ritual_for_char(2487)
                .is_none(),
            "an empty delta clears the ritual at once"
        );
        assert!(
            !p.account_data
                .characters
                .find_character(2487)
                .unwrap()
                .blood_ritual_active,
            "the character flag follows the cleared entry"
        );

        // And the unambiguous case: an empty spawn that is never confirmed.
        p.apply_blood_ritual_stat(CURRENT, false, 4_000);
        p.apply_blood_ritual_stat("", true, 5_000);
        p.settle_blood_ritual(5_000);
        assert!(
            p.account_data
                .characters
                .blood_ritual_for_char(2487)
                .is_some(),
            "still inside the window"
        );
        p.settle_blood_ritual(5_000 + 1_500);
        assert!(
            p.account_data
                .characters
                .blood_ritual_for_char(2487)
                .is_none(),
            "an unconfirmed empty spawn clears once it has settled"
        );
    }

    /// The pet-skin list arrives from its own endpoint, so a refresh whose
    /// char/list carried neither `OwnedSkins` nor `OwnedEmotes` (a mule response
    /// or a partial one) must still learn the pet skins.
    #[test]
    fn api_account_data_merges_pet_skins_without_a_wardrobe_list() {
        let key = AccountKey::generate();
        let id = AccountId::new("MAIN123").unwrap();
        let mut p = PacketProcessor::new_for_test(AccountData::new());
        p.set_selected_scope(key, id.clone());

        let data = realmhound_core::api::AccountData {
            account_id: Some("MAIN123".into()),
            owned_pet_skin_ids: vec![30445],
            ..Default::default()
        };
        p.apply_control(ControlMsg::ApplyApiAccountData(data, scope(key, &id, 1)));

        assert_eq!(*p.account_data.owned_wardrobe_ids, vec![30445]);
    }

    /// A stale API account-data completion (older generation) is rejected.
    #[test]
    fn stale_api_account_completion_is_rejected() {
        let key = AccountKey::generate();
        let id = AccountId::new("MAIN123").unwrap();
        let mut p = PacketProcessor::new_for_test(AccountData::new());
        p.set_selected_scope(key, id.clone());

        let data = realmhound_core::api::AccountData {
            account_id: Some("MAIN123".into()),
            ..Default::default()
        };
        p.apply_control(ControlMsg::ApplyApiAccountData(
            data.clone(),
            scope(key, &id, 2),
        ));
        assert_eq!(p.last_account_gen, 2);

        p.apply_control(ControlMsg::ApplyApiAccountData(data, scope(key, &id, 1)));
        assert_eq!(p.last_account_gen, 2, "older API completion rejected");
    }

    #[test]
    fn map_load_update_emits_no_duplicate_name_or_sensitive_info_logs() {
        let temp = tempfile::tempdir().unwrap();
        let debug_log = temp.path().join("debug.log");
        let info_log = temp.path().join("info.log");
        let raw_account_id = "12345678901234567";
        let client_lan_ip = Ipv4Addr::new(192, 168, 1, 77);

        let setup_processor = || {
            let mut p = PacketProcessor::new_for_test(AccountData::new());
            p.session.connection.saved_account_id = Some(raw_account_id.to_string());
            p.session.connection.main_connection = Some(ConnectionKey::new(
                client_lan_ip,
                51234,
                Ipv4Addr::new(54, 1, 2, 3),
                2050,
            ));
            p.session.connection.pending_account_verification = true;
            p.session.player.object_id = Some(1);
            p
        };

        let debug_out = std::fs::File::create(&debug_log).unwrap();
        let debug_sub = tracing_subscriber::fmt()
            .without_time()
            .with_ansi(false)
            .with_max_level(tracing::Level::DEBUG)
            .with_writer(move || debug_out.try_clone().unwrap())
            .finish();
        tracing::subscriber::with_default(debug_sub, || {
            let mut p = setup_processor();
            p.dispatch_event(identity_update(1, raw_account_id, "HeroName"));
            p.dispatch_event(identity_update(1, raw_account_id, "HeroName"));
            // Also verify connection close / disconnect never logs client LAN IP.
            let mut fin = disconnect_frame(51234, 0x11);
            fin.data[12..16].copy_from_slice(&client_lan_ip.octets());
            fin.data[16..20].copy_from_slice(&[54, 1, 2, 3]);
            p.process_available(vec![fin]);
        });

        let info_out = std::fs::File::create(&info_log).unwrap();
        let info_sub = tracing_subscriber::fmt()
            .without_time()
            .with_ansi(false)
            .with_max_level(tracing::Level::INFO)
            .with_writer(move || info_out.try_clone().unwrap())
            .finish();
        tracing::subscriber::with_default(info_sub, || {
            let mut p = setup_processor();
            p.dispatch_event(identity_update(1, raw_account_id, "HeroName"));
            p.dispatch_event(identity_update(1, raw_account_id, "HeroName"));
            let mut fin = disconnect_frame(51234, 0x11);
            fin.data[12..16].copy_from_slice(&client_lan_ip.octets());
            fin.data[16..20].copy_from_slice(&[54, 1, 2, 3]);
            p.process_available(vec![fin]);
        });

        let debug_text = std::fs::read_to_string(&debug_log).unwrap();
        assert_eq!(
            debug_text.matches("Detected player name: HeroName").count(),
            1,
            "debug logs: {debug_text}"
        );
        assert_eq!(
            debug_text.matches("Account verified").count(),
            1,
            "debug logs: {debug_text}"
        );
        assert!(
            !debug_text.contains(raw_account_id),
            "debug logs leaked account_id: {debug_text}"
        );
        assert!(
            !debug_text.contains("192.168.1.77"),
            "debug logs leaked client LAN IP: {debug_text}"
        );

        let info_text = std::fs::read_to_string(&info_log).unwrap();
        assert!(
            !info_text.contains("Detected player name"),
            "info logs: {info_text}"
        );
        assert!(
            !info_text.contains("Account verified"),
            "info logs: {info_text}"
        );
        assert!(
            !info_text.contains(raw_account_id),
            "info logs leaked account_id: {info_text}"
        );
        assert!(
            !info_text.contains("192.168.1.77"),
            "info logs leaked client LAN IP: {info_text}"
        );
    }
}

#[cfg(test)]
mod new_selected_tests {
    use std::sync::{Arc, RwLock};

    use realmhound_core::combat::CombatDatabase;
    use realmhound_core::loot::LootDatabase;
    use realmhound_core::vault::{AccountData, AccountDataRepository};
    use realmhound_core::Settings;

    use super::{PacketProcessor, ProcessorInitError};

    fn settings() -> Arc<RwLock<Settings>> {
        Arc::new(RwLock::new(Settings::default()))
    }

    #[test]
    fn maintenance_logs_named_jobs_once_and_retries_without_false_completion() {
        use realmhound_core::combat::CombatDatabase;
        use realmhound_core::maintenance::MaintenanceLog;

        let temp = tempfile::tempdir().unwrap();
        let combat_path = temp.path().join("combat.db");
        let log_path = temp.path().join("maintenance.log");
        let mut db = CombatDatabase::open_writer(&combat_path).unwrap();
        let control = rusqlite::Connection::open(&combat_path).unwrap();
        control
            .execute_batch(
                "CREATE TRIGGER fail_logged_repair BEFORE UPDATE ON historical_repairs
                 WHEN NEW.repair_id='encounter-grouping-v1'
                 BEGIN SELECT RAISE(ABORT,'maintenance log test'); END;",
            )
            .unwrap();
        let output = std::fs::File::create(&log_path).unwrap();
        let subscriber = tracing_subscriber::fmt()
            .without_time()
            .with_ansi(false)
            .with_writer(move || output.try_clone().unwrap())
            .finish();
        tracing::subscriber::with_default(subscriber, || {
            let mut log = MaintenanceLog::default();
            for _ in 0..3 {
                assert!(db.historical_repair_batch_logged(None, &mut log).is_err());
            }
            let failed = std::fs::read_to_string(&log_path).unwrap();
            assert!(!failed.contains("[MAINTENANCE] Completed"));
            assert_eq!(failed.matches("[MAINTENANCE] Failed;").count(), 1);
            assert_eq!(failed.matches("[MAINTENANCE] Retrying").count(), 1);
            control
                .execute_batch("DROP TRIGGER fail_logged_repair")
                .unwrap();
            db.historical_repair_batch_logged(None, &mut log).unwrap();
            let recovered = std::fs::read_to_string(&log_path).unwrap();
            assert_eq!(recovered.matches("[MAINTENANCE] Started").count(), 1);
            assert!(recovered.contains("[MAINTENANCE] Recovered after retry"));
            assert_eq!(
                recovered
                    .lines()
                    .filter(|line| line.contains("[MAINTENANCE] Completed")
                        && line.contains("encounter-grouping-v1"))
                    .count(),
                1
            );
            assert!(recovered.contains("encounter-grouping-v1"));
            assert!(!recovered.contains("name="));
            assert!(recovered.contains("elapsed_ms="));

            log.deferred("test-assets", "waiting for game assets");
            log.deferred("test-assets", "waiting for game assets");
            log.start("test-assets", 64, 100, true);
            log.complete("test-assets", 100);
            log.finish(&Ok(()));
            let completed = std::fs::read_to_string(&log_path).unwrap();
            assert_eq!(completed.matches("[MAINTENANCE] Deferred").count(), 1);
            assert!(completed.contains("[MAINTENANCE] Resumed"));
            assert!(completed.contains("cursor=64"));

            for _ in 0..32 {
                db.historical_repair_batch_logged(None, &mut log).unwrap();
            }
            let idle = std::fs::read_to_string(&log_path).unwrap();
            for _ in 0..4 {
                db.historical_repair_batch_logged(None, &mut log).unwrap();
            }
            assert_eq!(std::fs::read_to_string(&log_path).unwrap(), idle);
        });
    }

    #[test]
    fn repaired_history_refreshes_only_the_changed_history() {
        let mut processor = PacketProcessor::new_for_test(AccountData::new());
        let combat_0 = processor.view_state().combat_history_rev;
        let loot_0 = processor.view_state().loot_history_rev;
        processor.repaired_combat_dirty = true;
        processor.publish_repaired_history();
        assert_eq!(processor.view_state().combat_history_rev, combat_0 + 1);
        assert_eq!(processor.view_state().loot_history_rev, loot_0);
        processor.publish_repaired_history();
        assert_eq!(processor.view_state().combat_history_rev, combat_0 + 1);
        assert_eq!(processor.view_state().loot_history_rev, loot_0);
        processor.repaired_loot_dirty = true;
        processor.publish_repaired_history();
        assert_eq!(processor.view_state().combat_history_rev, combat_0 + 1);
        assert_eq!(processor.view_state().loot_history_rev, loot_0 + 1);
    }

    #[test]
    fn legacy_combat_finishes_before_loot_and_snapshot_excludes_new_fights() {
        let assets = realmhound_core::assets::get_asset_manager();
        if let Some(dir) = realmhound_core::assets::find_assets_dir() {
            assets.set_assets_dir(&dir);
        }
        if !assets.try_load() {
            eprintln!("skipping asset-dependent historical repair test");
            return;
        }
        let temp = tempfile::tempdir().unwrap();
        let combat = temp.path().join("combat.db");
        let loot = temp.path().join("loot.db");
        CombatDatabase::open_writer(&combat)
            .unwrap()
            .close()
            .unwrap();
        let conn = rusqlite::Connection::open(&combat).unwrap();
        conn.execute(
            "INSERT INTO fights(started_at,ended_at,dungeon,map_seed,boss_object_type,boss_name,
                 boss_max_hp,boss_start_hp,local_object_id,local_char_id,killed)
             VALUES(0,1000,'The Shatters',77,?1,'Old Queen',100,100,10,1,1)",
            [realmhound_core::assets::SHATTERS_QUEEN_TYPE],
        )
        .unwrap();
        conn.execute_batch("PRAGMA user_version=53").unwrap();
        drop(conn);
        LootDatabase::open_writer(&loot, None)
            .unwrap()
            .close()
            .unwrap();
        let conn = rusqlite::Connection::open(&loot).unwrap();
        conn.execute_batch(
            "INSERT INTO loot_drops(timestamp,dungeon,map_seed,char_id,char_name,class_id,fame,bag_type,mob_type,mob_name)
             VALUES(1001,'Synthetic Dungeon',77,1,'Player',768,0,1292,0,'Unknown');
             INSERT INTO loot_items(drop_id,slot,item_id,item_name) VALUES(1,0,7718,'Mark');
             PRAGMA user_version=22;"
        ).unwrap();
        drop(conn);
        let mut processor = PacketProcessor::new_selected(
            settings(),
            AccountData::new(),
            AccountDataRepository::for_profile(temp.path().join("account_data.json")),
            loot.clone(),
            combat.clone(),
            None,
            None,
        )
        .unwrap();
        let conn = rusqlite::Connection::open(&combat).unwrap();
        conn.execute(
            "INSERT INTO fights(started_at,ended_at,dungeon,map_seed,boss_object_type,boss_name,
                 boss_max_hp,boss_start_hp,local_object_id,local_char_id,killed)
             VALUES(2000,3000,'Other',77,999999,'Later Live Boss',100,100,10,1,1)",
            [],
        )
        .unwrap();
        let reader = rusqlite::Connection::open(&loot).unwrap();
        assert_eq!(
            reader
                .query_row("SELECT mob_type FROM loot_drops WHERE id=1", [], |r| r
                    .get::<_, i32>(0))
                .unwrap(),
            0
        );
        assert!(processor.combat.has_legacy_repairs().unwrap());
        processor.historical_maintenance_batch().unwrap();
        assert_eq!(
            reader
                .query_row(
                    "SELECT cursor FROM legacy_loot_repairs WHERE repair_id='loot-023-combat'",
                    [],
                    |r| r.get::<_, i64>(0)
                )
                .unwrap(),
            0
        );
        let mut repaired = false;
        for _ in 0..200 {
            processor.historical_maintenance_batch().unwrap();
            let name: String = reader
                .query_row("SELECT mob_name FROM loot_drops WHERE id=1", [], |r| {
                    r.get(0)
                })
                .unwrap();
            if name != "Unknown" {
                assert_eq!(name, "The Shattered Queen");
                repaired = true;
                break;
            }
        }
        assert!(
            repaired,
            "legacy Loot must eventually use the corrected historical fight"
        );
        assert_eq!(reader.query_row(
            "SELECT combat_cutoff FROM legacy_loot_repairs WHERE repair_id='loot-023-combat'",
            [],|r|r.get::<_,i64>(0)).unwrap(),1);
    }

    #[test]
    fn legacy_loot_correlation_uses_deferred_kill_proofs() {
        let assets = realmhound_core::assets::get_asset_manager();
        if let Some(dir) = realmhound_core::assets::find_assets_dir() {
            assets.set_assets_dir(&dir);
        }
        if !assets.try_load() {
            eprintln!("skipping asset-dependent historical repair test");
            return;
        }
        let red = realmhound_core::loot::RED_BEEHEMOTH_OBJECT_TYPE;
        assert!(assets.bag_attribution_proves_kill(red));
        for version in [12, 22] {
            let temp = tempfile::tempdir().unwrap();
            let combat = temp.path().join("combat.db");
            let loot = temp.path().join("loot.db");
            CombatDatabase::open_writer(&combat)
                .unwrap()
                .close()
                .unwrap();
            let combat_reader = rusqlite::Connection::open(&combat).unwrap();
            combat_reader.execute(
                "INSERT INTO fights(started_at,ended_at,dungeon,map_seed,boss_object_type,boss_name,
                     boss_max_hp,boss_start_hp,local_object_id,local_char_id,killed)
                 VALUES(1000,2000,'Realm',77,?1,'Red Beehemoth',100,100,10,1,0)",
                [red],
            ).unwrap();
            LootDatabase::open_writer(&loot, None)
                .unwrap()
                .close()
                .unwrap();
            let reader = rusqlite::Connection::open(&loot).unwrap();
            reader.execute_batch(
                "INSERT INTO loot_drops(timestamp,dungeon,map_seed,char_id,char_name,class_id,fame,bag_type,mob_type,mob_name)
                 VALUES(2002,'Realm',77,1,'Player',768,0,1292,0,'Unknown');
                 WITH RECURSIVE seq(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM seq WHERE n<63)
                 INSERT INTO loot_drops(timestamp,dungeon,map_seed,char_id,char_name,class_id,fame,bag_type,mob_type,mob_name)
                 SELECT 2002,'Other',900+n,1,'Player',768,0,1280,0,'Unknown' FROM seq;
                 INSERT INTO loot_drops(timestamp,dungeon,map_seed,char_id,char_name,class_id,fame,bag_type,mob_type,mob_name)
                 VALUES(2002,'Realm',77,1,'Player',768,0,1292,0,'Unknown');"
            ).unwrap();
            reader.execute(
                "INSERT INTO loot_drops(timestamp,dungeon,map_seed,char_id,char_name,class_id,fame,bag_type,mob_type,mob_name)
                 VALUES(2001,'Realm',77,1,'Player',768,0,1292,?1,'Red Beehemoth')",
                [red],
            ).unwrap();
            reader
                .execute_batch(&format!("PRAGMA user_version={version}"))
                .unwrap();
            let mut processor = PacketProcessor::new_selected(
                settings(),
                AccountData::new(),
                AccountDataRepository::for_profile(temp.path().join("account_data.json")),
                loot.clone(),
                combat.clone(),
                None,
                None,
            )
            .unwrap();
            combat_reader.execute(
                "INSERT INTO fights(started_at,ended_at,dungeon,map_seed,boss_object_type,boss_name,
                     boss_max_hp,boss_start_hp,local_object_id,local_char_id,killed)
                 VALUES(1000,2002,'Realm',77,?1,'Blue Beehemoth',100,100,10,1,1)",
                [realmhound_core::loot::BLUE_BEEHEMOTH_OBJECT_TYPE],
            ).unwrap();
            reader.execute_batch(
                "INSERT INTO loot_drops(timestamp,dungeon,map_seed,char_id,char_name,class_id,fame,bag_type,mob_type,mob_name)
                 VALUES(2002,'Realm',77,1,'Player',768,0,1292,0,'Unknown');"
            ).unwrap();
            assert_eq!(
                combat_reader
                    .query_row("SELECT killed FROM fights WHERE id=1", [], |r| r
                        .get::<_, i32>(0))
                    .unwrap(),
                0
            );
            let mut finished = false;
            let mut resumed = false;
            let checkpoint_sql = "SELECT cursor,cutoff,combat_cutoff,complete
                FROM legacy_loot_repairs WHERE repair_id='loot-023-combat-final'";
            for _ in 0..500 {
                let pending = processor.historical_maintenance_batch().unwrap().1;
                let checkpoint: (i64, i64, i64, bool) = reader
                    .query_row(checkpoint_sql, [], |r| {
                        Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
                    })
                    .unwrap();
                if !resumed && checkpoint.0 == 64 {
                    assert_eq!(checkpoint, (64, 66, 1, false));
                    assert!(processor.combat.loot_completion_repairs_complete().unwrap());
                    drop(processor);
                    processor = PacketProcessor::new_selected(
                        settings(),
                        AccountData::new(),
                        AccountDataRepository::for_profile(temp.path().join("account_data.json")),
                        loot.clone(),
                        combat.clone(),
                        None,
                        None,
                    )
                    .unwrap();
                    let restored: (i64, i64, i64, bool) = reader
                        .query_row(checkpoint_sql, [], |r| {
                            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
                        })
                        .unwrap();
                    assert_eq!(restored, checkpoint);
                    resumed = true;
                }
                if !pending {
                    finished = true;
                    break;
                }
            }
            assert!(finished, "maintenance must finish for Loot v{version}");
            assert!(resumed, "final correlation must resume across batches");
            assert_eq!(
                combat_reader
                    .query_row("SELECT killed FROM fights WHERE id=1", [], |r| r
                        .get::<_, i32>(0))
                    .unwrap(),
                1
            );
            let source: (i32, String) = reader
                .query_row(
                    "SELECT mob_type,mob_name FROM loot_drops WHERE id=1",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .unwrap();
            assert_eq!(
                source,
                (red, "Red Beehemoth".to_string()),
                "Loot v{version} must use the deferred kill proof, not a later live fight"
            );
            assert_eq!(
                reader
                    .query_row("SELECT mob_type FROM loot_drops WHERE id=65", [], |r| r
                        .get::<_, i32>(0))
                    .unwrap(),
                red,
                "the resumed batch must still use the frozen fight cutoff"
            );
            assert_eq!(
                reader
                    .query_row("SELECT mob_type FROM loot_drops WHERE id=67", [], |r| r
                        .get::<_, i32>(0))
                    .unwrap(),
                0,
                "later live bags stay outside the historical cutoff"
            );
        }
    }

    #[test]
    fn opens_writers_before_readers_and_persists() {
        let temp = tempfile::tempdir().unwrap();
        let loot_path = temp.path().join("databases").join("loot_history.db");
        let combat_path = temp.path().join("databases").join("combat_history.db");
        let repo = AccountDataRepository::for_profile(temp.path().join("account_data.json"));

        let processor = PacketProcessor::new_selected(
            settings(),
            AccountData::new(),
            repo,
            loot_path.clone(),
            combat_path.clone(),
            Some("ACCT-1".to_string()),
            None,
        )
        .expect("writers open for a valid profile");

        // The writers created both databases; a reader can now open each, proving
        // writer-before-reader ordering holds.
        assert!(combat_path.exists());
        assert!(loot_path.exists());
        assert!(CombatDatabase::open_reader_at(&combat_path).is_ok());
        assert!(LootDatabase::open_reader_at(&loot_path).is_ok());
        drop(processor);
    }

    #[test]
    fn propagates_combat_writer_failure_without_in_memory_fallback() {
        let temp = tempfile::tempdir().unwrap();
        // Make the combat database path unopenable by planting a directory there.
        let combat_path = temp.path().join("combat_history.db");
        std::fs::create_dir_all(&combat_path).unwrap();
        let loot_path = temp.path().join("loot_history.db");
        let repo = AccountDataRepository::for_profile(temp.path().join("account_data.json"));

        let error = match PacketProcessor::new_selected(
            settings(),
            AccountData::new(),
            repo,
            loot_path,
            combat_path,
            None,
            None,
        ) {
            Ok(_) => panic!("a broken combat writer must not degrade to in-memory"),
            Err(error) => error,
        };
        let ProcessorInitError::Database { label, .. } = error;
        assert_eq!(label, "combat");
    }
}

#[cfg(test)]
mod shot_bonus_tests {
    use std::sync::{Arc, RwLock};

    use realmhound_core::api::blood_ritual::BloodRitualDef;
    use realmhound_core::api::crucible::CrucibleDef;
    use realmhound_core::api::ClassExaltation;
    use realmhound_core::stats::ShotDamageBonus;
    use realmhound_core::vault::{AccountData, AccountDataRepository, CachedCharacter};
    use realmhound_core::Settings;

    use super::PacketProcessor;

    /// A processor over a throwaway profile, plus the character cache it can be
    /// fed. Same construction the other processor tests use.
    fn processor() -> (tempfile::TempDir, PacketProcessor) {
        let temp = tempfile::tempdir().unwrap();
        let repo = AccountDataRepository::for_profile(temp.path().join("account_data.json"));
        let processor = PacketProcessor::new_selected(
            Arc::new(RwLock::new(Settings::default())),
            AccountData::new(),
            repo,
            temp.path().join("loot_history.db"),
            temp.path().join("combat_history.db"),
            None,
            None,
        )
        .expect("writers open for a valid profile");
        (temp, processor)
    }

    /// A fully-exalted class: every stat at raw 50+ -> exalt level 5 -> Mastery
    /// level 4 -> +10% weapon damage.
    fn maxed_exalt(class_type: i32) -> ClassExaltation {
        ClassExaltation {
            class_type,
            attack: 108,
            defense: 164,
            speed: 76,
            dexterity: 103,
            vitality: 99,
            wisdom: 131,
            hp: 80,
            mp: 78,
        }
    }

    fn ritual_tier1() -> BloodRitualDef {
        BloodRitualDef {
            id: "5027802235043840".into(),
            tier: 1,
            hp_mult: 0.8,
            damage_mult: 1.24,
            loot_pct: 25.0,
        }
    }

    #[test]
    fn pushes_the_characters_mastery_and_ritual_into_the_engine() {
        // This is the whole point of the push: the engine reconstructs the
        // player's own weapon damage and cannot see any of these three inputs in
        // the packet stream. When the character is not known the engine must stay
        // neutral rather than apply a stale bonus from a previously loaded one.
        let (_temp, mut processor) = processor();
        assert_eq!(
            processor.combat.shot_damage_bonus(),
            ShotDamageBonus::none(),
            "no live character yet: neutral"
        );

        processor.live_char_id = Some(2538);
        processor.sync_shot_damage_bonus();
        assert_eq!(
            processor.combat.shot_damage_bonus(),
            ShotDamageBonus::none(),
            "unknown character: still neutral"
        );

        let character = CachedCharacter {
            char_id: 2538,
            class_id: 819,
            crucible_active: true,
            ..Default::default()
        };
        let cache = processor.account_data.characters_mut();
        cache.characters.push(character);
        cache.exaltation_stats.insert(819, maxed_exalt(819));
        cache.active_crucible = Some(CrucibleDef {
            // The season's Crucible carries no damage bonus of its own.
            damage_mult: 1.0,
            ..Default::default()
        });
        cache.set_blood_ritual_defs(vec![ritual_tier1()]);
        cache.blood_ritual_by_char.insert(2538, ritual_tier1().id);

        processor.sync_shot_damage_bonus();
        let bonus = processor.combat.shot_damage_bonus();
        assert_eq!(bonus.mastery, 1.1, "class mastery from exaltations");
        assert!((bonus.challenge - 1.24).abs() < 1e-6, "{bonus:?}");
        assert!((bonus.total() - 1.364).abs() < 1e-6, "{bonus:?}");
    }

    #[test]
    fn crucible_and_ritual_compound_and_the_marker_gates_the_crucible() {
        let (_temp, mut processor) = processor();
        processor.live_char_id = Some(7);
        let cache = processor.account_data.characters_mut();
        cache.characters.push(CachedCharacter {
            char_id: 7,
            class_id: 768,
            crucible_active: false,
            ..Default::default()
        });
        cache.active_crucible = Some(CrucibleDef {
            damage_mult: 1.15,
            ..Default::default()
        });

        // Not a Crucible character: the seasonal bonus must not apply.
        processor.sync_shot_damage_bonus();
        assert!((processor.combat.shot_damage_bonus().challenge - 1.0).abs() < 1e-6);

        processor
            .account_data
            .characters_mut()
            .find_character_mut(7)
            .unwrap()
            .crucible_active = true;
        processor.sync_shot_damage_bonus();
        assert!(
            (processor.combat.shot_damage_bonus().challenge - 1.15).abs() < 1e-6,
            "{:?}",
            processor.combat.shot_damage_bonus()
        );
    }
}

#[cfg(test)]
mod shutdown_tests {
    use std::sync::{Arc, RwLock};

    use realmhound_core::combat::CombatDatabase;
    use realmhound_core::vault::{AccountData, AccountDataRepository};
    use realmhound_core::Settings;

    use super::PacketProcessor;
    use crate::processing::contract::{DbCloseError, ShutdownReport};

    fn settings() -> Arc<RwLock<Settings>> {
        Arc::new(RwLock::new(Settings::default()))
    }

    fn paths(root: &std::path::Path) -> (std::path::PathBuf, std::path::PathBuf) {
        (
            root.join("databases").join("loot_history.db"),
            root.join("databases").join("combat_history.db"),
        )
    }

    #[test]
    fn final_drain_then_save_persists_account_data() {
        let temp = tempfile::tempdir().unwrap();
        let (loot_path, combat_path) = paths(temp.path());
        let account_json = temp.path().join("account_data.json");
        let repo = AccountDataRepository::for_profile(account_json.clone());

        let mut processor = PacketProcessor::new_selected(
            settings(),
            AccountData::new(),
            repo,
            loot_path,
            combat_path,
            None,
            None,
        )
        .unwrap();

        // Drain without a live tick; the save must land on disk before relaunch.
        processor.final_drain();
        assert!(processor.save_account_on_exit().is_ok());
        assert!(account_json.exists());
    }

    #[test]
    fn account_save_failure_is_surfaced() {
        let temp = tempfile::tempdir().unwrap();
        let (loot_path, combat_path) = paths(temp.path());
        // Plant a FILE where the parent dir must be, so create_dir_all fails.
        let blocker = temp.path().join("blocker");
        std::fs::write(&blocker, b"x").unwrap();
        let account_json = blocker.join("account_data.json");
        let repo = AccountDataRepository::for_profile(account_json);

        let mut processor = PacketProcessor::new_selected(
            settings(),
            AccountData::new(),
            repo,
            loot_path,
            combat_path,
            None,
            None,
        )
        .unwrap();

        processor.final_drain();
        let persistence = processor.save_account_on_exit();
        assert!(persistence.is_err());

        // A failed save yields a non-success report, blocking relaunch.
        let report = ShutdownReport::from_results(persistence, Ok(()));
        assert!(matches!(report, ShutdownReport::PersistenceFailed(_)));
        assert!(!report.is_success());
    }

    #[test]
    fn close_databases_truncates_wal_and_reader_still_opens() {
        let temp = tempfile::tempdir().unwrap();
        let (loot_path, combat_path) = paths(temp.path());
        let repo = AccountDataRepository::for_profile(temp.path().join("account_data.json"));

        let mut processor = PacketProcessor::new_selected(
            settings(),
            AccountData::new(),
            repo,
            loot_path,
            combat_path.clone(),
            None,
            None,
        )
        .unwrap();

        assert!(processor.close_databases().is_ok());

        // After a TRUNCATE checkpoint + close, the -wal tail is gone or empty.
        let wal = combat_path.with_file_name("combat_history.db-wal");
        if wal.exists() {
            assert_eq!(std::fs::metadata(&wal).unwrap().len(), 0);
        }
        assert!(CombatDatabase::open_reader_at(&combat_path).is_ok());
    }

    #[test]
    fn db_close_failure_is_surfaced() {
        // A manufactured close error maps to a non-success report; `from_results`
        // is the real epilogue path (no test-only production seam).
        let report = ShutdownReport::from_results(
            Ok(()),
            Err(DbCloseError::Combat("disk I/O error".to_string())),
        );
        assert!(matches!(report, ShutdownReport::DatabaseCloseFailed(_)));
        assert!(!report.is_success());
    }
}

#[cfg(test)]
mod dungeon_sound_tests {
    use super::{portal_sound_armed, PacketProcessor, PORTAL_MAP_SETTLE};
    use crate::processing::contract::{AudioCommand, WorkerAction};
    use crate::sound::EventSound;
    use realmhound_core::assets::get_asset_manager;
    use realmhound_core::protocol::data::{ObjectData, ObjectStatusData, WorldPosData};
    use realmhound_core::protocol::packets::UpdatePacket;
    use realmhound_core::protocol::TextPacket;
    use realmhound_core::settings::{DungeonSoundOverride, EventMode};
    use realmhound_core::vault::AccountData;
    use realmhound_core::GameEvent;
    use std::time::{Duration, Instant};

    fn plays(processor: &PacketProcessor) -> Vec<(EventSound, String, f32)> {
        processor
            .actions
            .iter()
            .filter_map(|action| match action {
                WorkerAction::Audio(AudioCommand::PlayEvent {
                    sound,
                    custom_key,
                    volume,
                    ..
                }) => Some((*sound, custom_key.clone(), *volume)),
                _ => None,
            })
            .collect()
    }

    fn configure_selected(processor: &PacketProcessor, dungeon: &str, volume: f32) {
        let mut settings = processor.settings.write().unwrap();
        settings.sound.dungeons.mode = EventMode::Selected;
        settings
            .sound
            .dungeons
            .overrides
            .push(DungeonSoundOverride {
                dungeon: dungeon.into(),
                volume,
                ping: true,
                portal: true,
            });
    }

    fn map_changed(display_name: &str, realm_name: &str, max_realm_score: i32) -> GameEvent {
        GameEvent::MapChanged {
            name: display_name.to_string(),
            display_name: display_name.to_string(),
            realm_name: realm_name.to_string(),
            fp: 1,
            current_realm_score: max_realm_score,
            max_realm_score,
            allows_api: true,
            is_dungeon: false,
            dungeon_modifiers: Vec::new(),
            dungeon_grade: None,
        }
    }

    fn portal_update(object_id: i32, object_type: u16) -> GameEvent {
        let obj = ObjectData {
            object_type,
            status: ObjectStatusData {
                object_id,
                pos: WorldPosData { x: 0.0, y: 0.0 },
                stats: Vec::new(),
            },
        };
        GameEvent::UpdateReceived(
            UpdatePacket {
                pos: WorldPosData { x: 0.0, y: 0.0 },
                level_type: 0,
                tiles: Vec::new(),
                new_objects: vec![obj],
                drops: Vec::new(),
            },
            0,
        )
    }

    fn available_dungeon_portal() -> Option<(std::sync::MutexGuard<'static, ()>, i32, &'static str)>
    {
        let guard = crate::test_support::asset_manager_guard();
        let manager = get_asset_manager();
        if let Some(dir) = realmhound_core::assets::find_assets_dir() {
            manager.set_assets_dir(&dir);
        }
        if !manager.try_load() {
            eprintln!("skipping portal FOV test: game assets not available");
            return None;
        }
        for name in ["Woodland Labyrinth", "Snake Pit", "Haunted Cemetery"] {
            if let Some(id) = crate::dungeon_sound::portal_icon_id(name) {
                if (0..=u16::MAX as i32).contains(&id) && manager.is_portal_object(id) {
                    return Some((guard, id, name));
                }
            }
        }
        eprintln!("skipping portal FOV test: no usable dungeon portal asset");
        None
    }

    fn text_event(name: &str, text: &str) -> GameEvent {
        GameEvent::TextReceived(TextPacket {
            name: name.to_string(),
            object_id: 100,
            num_stars: 0,
            bubble_time: 0,
            recipient: String::new(),
            text: text.to_string(),
            clean_text: text.to_string(),
            is_supporter: false,
            star_background: 0,
        })
    }

    #[test]
    fn player_callout_ping_plays_selected_dungeon_sound() {
        let mut processor = PacketProcessor::new_for_test(AccountData::new());
        processor.session.player.object_id = Some(1);
        configure_selected(&processor, "Woodland Labyrinth", 0.7);
        processor.dispatch_event(GameEvent::PlayerCallout {
            message:
                r#"{"k":"Dungeon.DropWithGrade","t":{"name":"Woodland Labyrinth","grade":"A"}}"#
                    .into(),
            sender_object_id: 42,
            number_of_stars: 10,
        });
        assert_eq!(
            plays(&processor),
            vec![(
                EventSound::Adept,
                "event:dungeon:Woodland Labyrinth".to_string(),
                0.7
            )]
        );
    }

    #[test]
    fn self_player_callout_ping_is_silent() {
        let mut processor = PacketProcessor::new_for_test(AccountData::new());
        processor.session.player.object_id = Some(42);
        configure_selected(&processor, "Woodland Labyrinth", 0.7);
        processor.dispatch_event(GameEvent::PlayerCallout {
            message:
                r#"{"k":"Dungeon.DropWithGrade","t":{"name":"Woodland Labyrinth","grade":"A"}}"#
                    .into(),
            sender_object_id: 42,
            number_of_stars: 10,
        });
        assert!(plays(&processor).is_empty());
    }

    #[test]
    fn unrelated_player_callout_is_silent() {
        let mut processor = PacketProcessor::new_for_test(AccountData::new());
        processor.settings.write().unwrap().sound.dungeons.mode = EventMode::All;
        processor.dispatch_event(GameEvent::PlayerCallout {
            message: r#"{"k":"Player.Ping","t":{}}"#.into(),
            sender_object_id: 42,
            number_of_stars: 10,
        });
        assert!(plays(&processor).is_empty());
    }

    #[test]
    fn text_payload_fallback_ping_plays_selected_dungeon_sound() {
        let mut processor = PacketProcessor::new_for_test(AccountData::new());
        configure_selected(&processor, "Woodland Labyrinth", 0.6);
        processor.dispatch_event(text_event(
            "",
            r#"{"k":"Dungeon.DropWithGrade","t":{"name":"Woodland Labyrinth","grade":"A"}}"#,
        ));
        assert_eq!(
            plays(&processor),
            vec![(
                EventSound::Adept,
                "event:dungeon:Woodland Labyrinth".to_string(),
                0.6
            )]
        );

        processor.actions.clear();
        processor.dispatch_event(text_event(
            "Someone",
            "Woodland Labyrinth (Grade A) just dropped!",
        ));
        assert!(plays(&processor).is_empty());
    }

    #[test]
    fn portal_sound_arming_requires_settled_non_hub_map() {
        let now = Instant::now();
        let old = now - PORTAL_MAP_SETTLE - Duration::from_secs(1);
        assert!(portal_sound_armed(false, Some(old), now));
        assert!(!portal_sound_armed(false, Some(now), now));
        assert!(!portal_sound_armed(true, Some(old), now));
        assert!(!portal_sound_armed(false, None, now));
    }

    #[test]
    fn fov_portal_sound_respects_hub_and_map_load_gates() {
        let Some((_guard, portal_type, dungeon)) = available_dungeon_portal() else {
            return;
        };
        let portal_type = u16::try_from(portal_type).expect("portal fits object_type");

        // Hub maps never alert for portals.
        let mut hub = PacketProcessor::new_for_test(AccountData::new());
        configure_selected(&hub, dungeon, 0.5);
        hub.dispatch_event(map_changed("Nexus", "", 0));
        hub.map_entered_at = Some(Instant::now() - PORTAL_MAP_SETTLE - Duration::from_secs(1));
        hub.dispatch_event(portal_update(1, portal_type));
        assert!(plays(&hub).is_empty());

        // A realm's map-load portal is recorded but silent; a later portal fires.
        let mut realm = PacketProcessor::new_for_test(AccountData::new());
        configure_selected(&realm, dungeon, 0.5);
        realm.dispatch_event(map_changed("Realm of the Mad God", "NexusPortal.Mesa", 100));
        realm.dispatch_event(portal_update(1, portal_type));
        assert!(plays(&realm).is_empty());
        assert!(realm.portal_spawns.contains_key(&1));

        realm.map_entered_at = Some(Instant::now() - PORTAL_MAP_SETTLE - Duration::from_secs(1));
        realm.dispatch_event(portal_update(2, portal_type));
        assert_eq!(
            plays(&realm),
            vec![(EventSound::Adept, format!("event:dungeon:{dungeon}"), 0.5)]
        );
    }
}
