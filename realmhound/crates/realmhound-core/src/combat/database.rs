//! SQLite persistence for reconstructed boss fights.
//!
//! Mirrors the concurrency model of [`crate::loot::LootDatabase`]: a single
//! writer connection owned by the worker thread (WAL + busy timeout) so the UI
//! can open a read-only connection concurrently.

use rusqlite::{params, Connection, OpenFlags, OptionalExtension, Result as SqlResult};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use super::types::{
    AbilityActivation, BoostWindow, CompletedFight, DamageProvenance, DamageTakenProvenance,
    FightParticipant, FightSelection, ItemProcContribution, LethalStrikeContribution,
    ParticipantEndStatus, PatternContribution, PetInfo, SummonContribution, WeaponContribution,
};

#[path = "history_cards.rs"]
mod history_cards;
#[path = "legacy_repairs.rs"]
mod legacy_repairs;
#[path = "maintenance.rs"]
mod maintenance;
pub use history_cards::FightCardCursor;
pub use maintenance::RepairBatch;

/// Database schema version for migrations.
pub const SCHEMA_VERSION: i32 = 75;

/// Highest combat-history schema version this build can validate and open. Used
/// by flat-layout migration to reject databases written by a newer build.
pub const SUPPORTED_SCHEMA_VERSION: i32 = SCHEMA_VERSION;

/// Core tables every valid combat-history database must contain, independent of
/// schema version. Used by flat-layout migration to validate a backup.
pub const REQUIRED_TABLES: &[&str] = &["fights", "fight_participants"];

/// How long before a fight starts a correlated loot drop may register (ms).
/// Bag packets occasionally arrive a moment before the death event is parsed.
pub const LOOT_LINK_PRE_MS: i64 = 60_000;

/// How long after a fight ends a correlated loot drop may register (ms). Bags
/// dropped offscreen only appear when the player later walks into the area, so
/// this trailing window is generous.
pub const LOOT_LINK_POST_MS: i64 = 600_000;

// CROSS JOIN keeps SQLite from starting with every historical departure.
// Returns every participant row whose fight was active when the death happened.
// The caller updates all of them: a death belongs to every concurrently tracked
// fight card (main boss, minion, phase), but never to an earlier card that had
// already ended.
const REMOTE_DEATH_CANDIDATES_SQL: &str = "SELECT fp.id, fp.name
     FROM fights f INDEXED BY idx_fights_ended
     CROSS JOIN fight_participants fp ON fp.fight_id = f.id
     WHERE fp.end_status = 'nexused' AND fp.grave_type = 0
       AND f.started_at <= ?2 AND f.ended_at >= ?1";

/// A stored fight row (header) as read back for the UI.
#[derive(Debug, Clone)]
pub struct FightRecord {
    /// Database row id.
    pub id: i64,
    /// Fight start (epoch millis).
    pub started_at: i64,
    /// Fight end (epoch millis).
    pub ended_at: i64,
    /// Dungeon / map name.
    pub dungeon: String,
    /// When the local player entered this dungeon instance (epoch millis), or
    /// `None` outside a groupable dungeon and for rows recorded before this was
    /// tracked. Drives the encounter card's total dungeon time.
    pub dungeon_entered_at: Option<i64>,
    /// Dungeon modifier id tokens active for this fight's map instance. Empty
    /// for realms/hubs and for rows recorded before mods were tracked.
    pub dungeon_modifiers: Vec<String>,
    /// Map seed.
    pub map_seed: i32,
    /// Boss object type.
    pub boss_object_type: i32,
    /// Resolved boss name.
    pub boss_name: String,
    /// Boss max HP.
    pub boss_max_hp: i32,
    /// Boss HP when first observed.
    pub boss_start_hp: i32,
    /// Local player's object id in this fight.
    pub local_object_id: i32,
    /// Local player's character id (0 if unknown / pre-v2 rows).
    pub local_char_id: i32,
    /// Whether the boss was killed.
    pub killed: bool,
    /// Local player's close calls (HP dips below 20% max) during this fight.
    /// 0 for pre-feature rows.
    pub local_close_calls: i32,
    /// For an aggregated aux summary row (e.g. Spectral Key, Overseer Eyesmall),
    /// the number of distinct member instances seen this run; drives the "xN"
    /// count. `None` for ordinary boss fights and legacy rows.
    pub aux_member_count: Option<i32>,
    /// Moonlight Village spirits collected during this fight (0 for other bosses
    /// and for rows recorded before spirit tracking).
    pub spirits: i32,
    /// Whether the fight was played in Moonlight Village's Leisurely Mode (a
    /// Tofu Delicacy was consumed). False for every other dungeon and for rows
    /// recorded before the mode was tracked.
    pub leisurely: bool,
    /// Whether the local player took Moonlight Village's Challenge Mode (they
    /// whacked the Challenge Gate, which pet-stasises them for the run). False
    /// for every other dungeon and for rows recorded before the mode was
    /// tracked.
    pub petless: bool,
    /// Whether this Spectral Penitentiary fight was hard mode (its mini-bosses'
    /// objective-cleared taunts; Soulwarden Murcian only when both taunted).
    /// False for every other dungeon and for rows recorded before the mode was
    /// tracked.
    pub spectral_hm: bool,
    /// Whether the fight was a Shatters hard-mode variant (the renamed bosses
    /// are revealed only in hard mode). False for every other dungeon and for
    /// rows recorded before the mode was tracked.
    pub shatters_hm: bool,
    /// Time the boss was vulnerable and taking damage, in ms. `0` means unknown
    /// (rows recorded before this was tracked), so damage-per-minute falls back
    /// to the whole fight duration.
    pub boss_uptime_ms: i64,
    /// The local player's stat/condition boost windows during this fight, in time
    /// order. Empty for rows recorded before this was tracked.
    pub boosts: Vec<BoostWindow>,
    /// The local player's ability activations during this fight, in time order.
    /// Empty for rows recorded before this was tracked.
    pub abilities: Vec<AbilityActivation>,
    /// Participants (sorted by damage descending as stored).
    pub participants: Vec<ParticipantRecord>,
}

impl FightRecord {
    /// Fight duration in milliseconds.
    pub fn duration_ms(&self) -> i64 {
        (self.ended_at - self.started_at).max(0)
    }

    /// Total attributed damage across the fight's participants.
    pub fn total_damage(&self) -> i64 {
        self.participants.iter().map(|p| p.damage).sum()
    }
}

/// A running per-dungeon time counter row. Accumulated independently of the
/// Combat History tracked-boss toggles: every dungeon run entered contributes
/// its elapsed time (entry -> final boss death when killed, else entry -> exit).
#[derive(Debug, Clone)]
pub struct DungeonTimeTotal {
    /// Normalized dungeon / map name.
    pub dungeon: String,
    /// Total time spent across all runs of this dungeon, in milliseconds.
    pub total_time_ms: i64,
    /// Number of runs in which the final boss was killed.
    pub completions: i64,
}

/// A grouped multi-phase encounter: its ordered phases plus an aggregated
/// participant roster summed across all phases.
#[derive(Debug, Clone)]
pub struct EncounterRecord {
    /// Opaque run id (selection identity).
    pub run_id: String,
    /// Curated encounter id.
    pub encounter_id: String,
    /// Canonical display name.
    pub display_name: String,
    /// Dungeon / map name.
    pub dungeon: String,
    /// Run start (epoch millis) - earliest phase start.
    pub started_at: i64,
    /// Run end (epoch millis) - latest phase end.
    pub ended_at: i64,
    /// Whether the anchor (or any phase) was killed.
    pub killed: bool,
    /// Whether the run was played in Moonlight Village's Leisurely Mode (a Tofu
    /// Delicacy was consumed). False for every other dungeon.
    pub leisurely: bool,
    /// Whether the local player took Moonlight Village's Challenge Mode (they
    /// whacked the Challenge Gate). False for every other dungeon.
    pub petless: bool,
    /// Whether the run was played in The Shatters' hard mode. False for every
    /// other dungeon.
    pub shatters_hm: bool,
    /// Whether the run was Spectral Penitentiary's hard mode: the dungeon only is
    /// when Soulwarden Murcian was, so this mirrors his row. False for every
    /// other dungeon, and for a run that escaped before reaching him.
    pub spectral_hm: bool,
    /// Object type of the run anchor (last real boss) for the header icon.
    pub anchor_object_type: i32,
    /// Member phase fights, ordered by start time.
    pub phases: Vec<FightRecord>,
    /// Participant roster aggregated across every phase.
    pub roster: Vec<ParticipantRecord>,
}

impl EncounterRecord {
    /// Sum of the per-phase active durations in milliseconds (excludes the idle
    /// gaps between phases, so encounter DPS is not diluted by downtime).
    pub fn active_duration_ms(&self) -> i64 {
        // Active combat time counts only the "big boss" phases: add-on rows
        // (aggregated aux summaries and treasure crates) overlap the main fight
        // in wall-clock and would inflate the total past the dungeon time. Union
        // the remaining intervals so rare simultaneous bosses are not double
        // counted either.
        let mut intervals: Vec<(i64, i64)> = self
            .phases
            .iter()
            .filter(|p| !is_addon_phase(p))
            .map(|p| (p.started_at, p.ended_at.max(p.started_at)))
            .collect();
        intervals.sort_by_key(|iv| iv.0);
        let mut total = 0i64;
        let mut cur: Option<(i64, i64)> = None;
        for (s, e) in intervals {
            match cur {
                None => cur = Some((s, e)),
                Some((cs, ce)) if s <= ce => cur = Some((cs, ce.max(e))),
                Some((cs, ce)) => {
                    total += ce - cs;
                    cur = Some((s, e));
                }
            }
        }
        if let Some((cs, ce)) = cur {
            total += ce - cs;
        }
        total
    }

    /// Total dungeon time in milliseconds: from the moment the local player
    /// entered the dungeon instance to the final boss death (latest phase end).
    /// Falls back to the earliest phase start for legacy rows lacking a recorded
    /// entry time, and clamps the start to no later than the earliest phase so it
    /// can never read as shorter than the fighting itself.
    pub fn total_dungeon_ms(&self) -> i64 {
        let earliest_phase_start = self
            .phases
            .iter()
            .map(|p| p.started_at)
            .min()
            .unwrap_or(self.started_at)
            .min(self.started_at);
        let effective_start = match self
            .phases
            .iter()
            .filter_map(|p| p.dungeon_entered_at)
            .min()
        {
            Some(entry) => entry.min(earliest_phase_start),
            None => earliest_phase_start,
        };
        (self.ended_at - effective_start).max(0)
    }

    /// Total attributed damage across the roster.
    pub fn total_damage(&self) -> i64 {
        self.roster.iter().map(|p| p.damage).sum()
    }

    /// Total local-player close calls across every phase.
    pub fn total_close_calls(&self) -> i64 {
        self.phases.iter().map(|p| p.local_close_calls as i64).sum()
    }
}

/// A stored participant row.
#[derive(Debug, Clone)]
pub struct ParticipantRecord {
    /// Player object id.
    pub object_id: i32,
    /// Object type (class or skin id).
    pub object_type: i32,
    /// Skin id (0 = default class sprite). `object_type` stays the class id.
    pub skin_id: i32,
    /// Clothing/accessory dye textures (0 = none).
    pub tex1: u32,
    pub tex2: u32,
    /// Player name.
    pub name: String,
    /// Equipment ids (weapon, ability, armor, ring).
    pub equipment: [i32; 4],
    /// Per-slot enchant ids matching `equipment` (weapon, ability, armor, ring).
    pub equipment_enchants: [Vec<u16>; 4],
    /// Attributed damage.
    pub damage: i64,
    /// Attributed hits.
    pub hits: i64,
    /// Whether this is the local player.
    pub is_local: bool,
    /// Damage provenance.
    pub provenance: DamageProvenance,
    /// End-of-fight status (present / died / nexused) for the death icon.
    pub end_status: ParticipantEndStatus,
    /// The player's associated pet, when matched. `None` for rows
    /// recorded before pet capture existed.
    pub pet: Option<PetInfo>,
    /// Total damage taken from fight enemies (post-defense), or `None` when
    /// unavailable / not recorded (pre-feature rows). Rendered as "-" when `None`.
    pub damage_taken: Option<i64>,
    /// How `damage_taken` was derived (meaningful only when `Some`).
    pub damage_taken_provenance: DamageTakenProvenance,
    /// Damage negated by defense and other post-defense mitigation (the "Mell stat"), local player only, or `None` for remote players and
    /// pre-feature rows. Rendered as "-" when `None`.
    pub damage_blocked: Option<i64>,
    /// Damage dealt to Oryx 3 while Guarded (subset of `damage`), or `None` for
    /// pre-feature rows.
    pub guarded_damage: Option<i64>,
    /// Hits landed on Oryx 3 while Guarded (subset of `hits`), or `None` for
    /// pre-feature rows.
    pub guarded_hits: Option<i64>,
    /// Incoming hits that were valued into `damage_taken` ("shots tanked"), or
    /// `None` for rows recorded before this was tracked.
    pub damage_taken_hits: Option<i64>,
    /// Summon/pet-sourced damage included in `damage` (0 for pre-feature rows).
    pub summon_damage: i64,
    /// Summon/pet-sourced hits included in `hits` (0 for pre-feature rows).
    pub summon_hits: i64,
    /// Per-summon/pet breakdown; empty for pre-feature rows.
    pub summons: Vec<SummonContribution>,
    /// The local player's damage split per weapon (highest damage first). Empty
    /// for remote players and for rows recorded before this was tracked.
    pub weapons: Vec<WeaponContribution>,
    /// Damage the server attributed to this player directly in a damage packet
    /// (ability/DoT/proc), separate from the self-computed weapon rows. 0 for
    /// remote players and for rows recorded before this was tracked.
    pub packet_damage: i64,
    /// Number of local damage packets behind `packet_damage`.
    pub packet_hits: u64,
}

/// Combat history database manager.
pub struct CombatDatabase {
    conn: Connection,
    /// Lazily opened read-only connection to `loot_history.db` for maintenance.
    loot_reader: Option<(std::path::PathBuf, Connection)>,
    /// Cached JSON array of boss-mark item IDs once game assets are loaded.
    boss_mark_ids_json: Option<String>,
}

/// A lightweight fight summary for the list view (no full participant rows).
///
/// Loading the list avoids the N+1 cost of pulling every participant for every
/// fight; only [`CombatDatabase::fight_detail`] hydrates the roster.
#[derive(Debug, Clone)]
pub struct FightSummary {
    /// Database row id.
    pub id: i64,
    /// Fight start (epoch millis).
    pub started_at: i64,
    /// Fight end (epoch millis).
    pub ended_at: i64,
    /// Dungeon / map name.
    pub dungeon: String,
    /// Map instance seed (0 when unknown). Correlates a card with Loot History
    /// drops from the same map instance.
    pub map_seed: i32,
    /// Boss object type.
    pub boss_object_type: i32,
    /// Resolved boss name.
    pub boss_name: String,
    /// Boss max HP.
    pub boss_max_hp: i32,
    /// Boss HP when first observed.
    pub boss_start_hp: i32,
    /// Local player's character id (0 if unknown).
    pub local_char_id: i32,
    /// Whether the boss was killed.
    pub killed: bool,
    /// Number of participants attributed to this fight.
    pub participant_count: i64,
    /// Local participant's object type (class/skin id) for the character icon.
    pub local_object_type: Option<i32>,
    /// Local participant's recorded skin id (0 = default), used to render the
    /// card's character icon with its stored appearance when the character is no
    /// longer in the live account cache (e.g. after death).
    pub local_skin_id: i32,
    /// Local participant's recorded cloth dye.
    pub local_tex1: u32,
    /// Local participant's recorded accessory dye.
    pub local_tex2: u32,
    /// Whether the local player died during this fight/encounter.
    pub local_died: bool,
    /// Local player's close calls summed across the row's phases.
    pub local_close_calls: i64,
    /// For a grouped multi-phase encounter, its opaque run id; `None` for a
    /// standalone fight. When set, `id` is 0 and the row represents a group.
    pub encounter_run_id: Option<String>,
    /// For a grouped encounter, its curated id (e.g. "cultist_hideout").
    pub encounter_id: Option<String>,
    /// Number of phases folded into this row (1 for a standalone fight).
    pub phase_count: i64,
    /// Killed bosses in this row as `(object_type, name)` pairs, in kill order.
    /// For a standalone fight this is just the fought boss; for a grouped
    /// encounter it lists the distinct real (non-aux) bosses that were killed.
    /// Drives the boss line on the history card; the object type lets the UI
    /// drop filtered-out members (e.g. treasure crates) from the line.
    pub killed_bosses: Vec<(i32, String)>,
    /// "Flawless" performance marker: set only for Exaltation
    /// dungeon boss cards where at least one participant finished the fight
    /// (never died/nexused), dealt a substantial share of the boss's HP, and
    /// took zero observed damage across every tracked entity in the card. The UI
    /// greys the participant-count marker when set.
    pub flawless: bool,
    /// "Lone fighter" marker: set only for Exaltation dungeon cards where the
    /// boss was killed, the local player finished the fight (present) and dealt
    /// damage, and no other named participant dealt any attributed damage across
    /// the main boss or any additional tracked entity in the card. Computed at
    /// read time from stored participant data, so it applies to legacy cards.
    pub lone_fighter: bool,
    /// "Last hero standing" marker: set only for Exaltation dungeon cards where
    /// the boss was killed, the local player finished (present) at the main-boss
    /// anchor, and every other participant died or nexused (with at least one
    /// such other participant). Computed at read time from stored data.
    pub last_hero_standing: bool,
    /// "Most damage taken" marker: set only for Exaltation dungeon cards where the
    /// boss was killed and the local player took strictly more damage than every
    /// other detected teammate (with at least one other participant). Computed at
    /// read time from stored data.
    pub most_damage_taken: bool,
    /// Whether the run was played in Moonlight Village's Leisurely Mode (a Tofu
    /// Delicacy was consumed), which shortens the phases and reduces the loot.
    /// False for every other dungeon; set for the whole run when any of its
    /// phases recorded it.
    pub leisurely: bool,
    /// Whether the local player took Moonlight Village's Challenge Mode (they
    /// whacked the Challenge Gate and lost their pet to a permanent stasis),
    /// which makes the run harder. False for every other dungeon; set for the
    /// whole run when any of its phases recorded it.
    pub petless: bool,
    /// Whether the run was Spectral Penitentiary's hard mode, which the dungeon
    /// only is when Soulwarden Murcian was (both mini-bosses cleared every
    /// objective). False for every other dungeon and for runs that never reached
    /// him.
    pub spectral_hm: bool,
    /// Whether the run was played in The Shatters' hard mode. False for every
    /// other dungeon; set for the whole run when any of its phases recorded it.
    pub shatters_hm: bool,
    /// Object type whose current name and sprite represent this encounter in the
    /// UI: one variant per encounter (the most recently recorded one), so a
    /// history that spans a seasonal reskin reads and draws uniformly. Equal to
    /// `boss_object_type` when the encounter has no reskin. Kept separate from
    /// `boss_object_type` so filtering and detection keep using the stored id.
    pub display_object_type: i32,
}

impl FightSummary {
    /// Fight duration in milliseconds.
    pub fn duration_ms(&self) -> i64 {
        (self.ended_at - self.started_at).max(0)
    }

    /// The selection identity for this row (group run id, or single fight id).
    pub fn selection(&self) -> FightSelection {
        match &self.encounter_run_id {
            Some(run) => FightSelection::Encounter(run.clone()),
            None => FightSelection::Single(self.id),
        }
    }

    /// Whether this row groups multiple phases of an encounter.
    pub fn is_encounter(&self) -> bool {
        self.encounter_run_id.is_some()
    }
}

/// Aggregated local-participant stats for a grouped encounter, gathered in one
/// pass over its phases. Backs the character icon and the "Died" status marker.
#[derive(Debug, Clone, Default)]
struct LocalStats {
    participant_count: i64,
    local_object_type: Option<i32>,
    local_skin_id: i32,
    local_tex1: u32,
    local_tex2: u32,
    local_died: bool,
}

/// Filters for querying stored fights. All fields are optional; an empty query
/// returns the most recent fights.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct FightQuery {
    /// Free-text match against boss name or dungeon (case-insensitive LIKE).
    pub text: Option<String>,
    /// Exact dungeon name.
    pub dungeon: Option<String>,
    /// Exact boss object type.
    pub boss_object_type: Option<i32>,
    /// Exact local character id (0/unknown fights are excluded when set).
    pub char_id: Option<i32>,
    /// Exact participant IGN: restrict to fights this player took part in.
    pub player_name: Option<String>,
    /// Exact participant count: restrict to cards whose roster size matches.
    /// Standalone fights count all participant rows; grouped encounters count
    /// distinct object ids across every phase, matching the displayed count.
    pub participant_count: Option<i64>,
    /// Only fights started at or after this epoch-ms.
    pub after: Option<i64>,
    /// Only fights started at or before this epoch-ms.
    pub before: Option<i64>,
    /// Restrict to these boss-group keys (see `BossGroup::as_str`). `None` (or
    /// empty) applies no group filter. Fights with a NULL `boss_group` (ungated)
    /// are excluded whenever a non-empty filter is set.
    pub groups: Option<Vec<String>>,
    /// Secret-stat card filters. When any are set, `list_fights` keeps only cards
    /// matching at least one of the enabled flags (union), computed at read time.
    /// "Lone fighter" card.
    pub filter_lone_fighter: bool,
    /// "Last hero standing" card.
    pub filter_last_hero: bool,
    /// "Most damage taken" card.
    pub filter_most_damage_taken: bool,
    /// Card where the local player had at least one close call.
    pub filter_close_calls: bool,
}

impl CombatDatabase {
    /// Open or create the combat database (writer connection) at an explicit path.
    pub fn open_writer(path: &Path) -> SqlResult<Self> {
        Self::open_writer_with_loot(path, None)
    }

    /// Open or create the combat database (writer connection), pairing it with a
    /// loot-history database. Recurring historical corrections run in deferred
    /// maintenance; schema-version migrations still run while opening.
    pub fn open_writer_with_loot(path: &Path, loot_path: Option<&Path>) -> SqlResult<Self> {
        Self::open_writer_checked(path, loot_path, crate::compat::MIN_SUPPORTED_EPOCH).map_err(
            |err| match err {
                crate::compat::CompatDbError::Sqlite(e) => e,
                other => rusqlite::Error::UserFunctionError(Box::new(other)),
            },
        )
    }

    /// Open or create the combat database after running the Layer 2 compat
    /// epoch check against `min_supported_epoch` before any schema migration.
    pub fn open_writer_checked(
        path: &Path,
        loot_path: Option<&Path>,
        min_supported_epoch: u32,
    ) -> Result<Self, crate::compat::CompatDbError> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).ok();
        }
        let conn = Connection::open(path)?;
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        crate::compat::check_db_compat_epoch(&conn, min_supported_epoch)?;
        Self::apply_concurrency_pragmas(&conn)?;
        let mut db = Self {
            conn,
            loot_reader: None,
            boss_mark_ids_json: None,
        };
        db.initialize(loot_path)?;
        Ok(db)
    }

    /// Open a read-only connection (for the UI) at an explicit path. The writer
    /// must have created the file/schema first.
    pub fn open_reader_at(path: &Path) -> SqlResult<Self> {
        let conn = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_ONLY
                | OpenFlags::SQLITE_OPEN_URI
                | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        conn.execute_batch(
            "PRAGMA query_only = ON;
             PRAGMA temp_store = MEMORY;
             PRAGMA cache_size = -64000;
             PRAGMA mmap_size = 268435456;",
        )?;
        Ok(Self {
            conn,
            loot_reader: None,
            boss_mark_ids_json: None,
        })
    }

    /// Changes committed by other connections, compared on this connection only.
    pub fn data_version(&self) -> SqlResult<i64> {
        self.conn
            .query_row("PRAGMA data_version", [], |row| row.get(0))
    }

    /// Open an in-memory database (for tests).
    pub fn open_in_memory() -> SqlResult<Self> {
        let conn = Connection::open_in_memory()?;
        let mut db = Self {
            conn,
            loot_reader: None,
            boss_mark_ids_json: None,
        };
        db.initialize(None)?;
        Ok(db)
    }

    /// Checkpoint the WAL and close, so a following relaunch leaves no `-wal` tail.
    pub fn close(mut self) -> SqlResult<()> {
        self.loot_reader = None;
        let _ = self.conn.execute_batch("PRAGMA optimize;");
        let _: (i64, i64, i64) =
            self.conn
                .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| {
                    Ok((row.get(0)?, row.get(1)?, row.get(2)?))
                })?;
        self.conn.close().map_err(|(_, err)| err)
    }

    fn apply_concurrency_pragmas(conn: &Connection) -> SqlResult<()> {
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        let _: String = conn.query_row("PRAGMA journal_mode=WAL", [], |row| row.get(0))?;
        conn.execute_batch(
            "PRAGMA synchronous = NORMAL;
             PRAGMA temp_store = MEMORY;
             PRAGMA cache_size = -64000;
             PRAGMA mmap_size = 268435456;",
        )?;
        Ok(())
    }

    fn initialize(&mut self, _loot_path: Option<&Path>) -> SqlResult<()> {
        let version: i32 = self
            .conn
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .unwrap_or(0);
        if version == 0 {
            self.create_tables()?;
            self.conn.execute_batch(maintenance::PROGRESS_SCHEMA)?;
            self.conn.execute_batch(maintenance::SCHEMA)?;
            self.conn.execute_batch(history_cards::SCHEMA)?;
            self.conn
                .execute_batch(&format!("PRAGMA user_version = {}", SCHEMA_VERSION))?;
        } else if version < SCHEMA_VERSION {
            self.migrate(version)?;
        }
        self.ensure_compat_schema()?;
        Ok(())
    }

    fn ensure_compat_schema(&self) -> SqlResult<()> {
        self.conn.execute_batch(crate::compat::RH_META_SCHEMA)?;
        let has_repairs: bool = self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='historical_repairs')",
            [],
            |row| row.get(0),
        )?;
        if has_repairs {
            for (column, definition) in [
                ("retry_count", "INTEGER NOT NULL DEFAULT 0"),
                ("last_error", "TEXT"),
            ] {
                if !self.column_exists("historical_repairs", column)? {
                    self.conn.execute_batch(&format!(
                        "ALTER TABLE historical_repairs ADD COLUMN {column} {definition};"
                    ))?;
                }
            }
        }
        Ok(())
    }

    /// Read the stamped compat epoch from `rh_meta` (`0` if unstamped).
    pub fn read_compat_epoch(&self) -> SqlResult<u32> {
        crate::compat::read_rh_meta_epoch(&self.conn)
    }

    /// Count remaining, completed, and abandoned historical repair rows.
    ///
    /// Excludes the permanent live watermark row `live-loot-proofs-v1`.
    pub fn pending_work(&self) -> SqlResult<crate::compat::PendingSummary> {
        let has_repairs: bool = self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='historical_repairs')",
            [],
            |row| row.get(0),
        )?;
        if !has_repairs {
            return Ok(crate::compat::PendingSummary::default());
        }
        self.conn.query_row(
            "SELECT
                COALESCE(SUM(CASE WHEN complete = 0 THEN 1 ELSE 0 END), 0),
                COALESCE(SUM(CASE WHEN complete = 1 THEN 1 ELSE 0 END), 0),
                COALESCE(SUM(CASE WHEN complete = 2 THEN 1 ELSE 0 END), 0)
             FROM historical_repairs
             WHERE repair_id != 'live-loot-proofs-v1'",
            [],
            |row| {
                Ok(crate::compat::PendingSummary {
                    pending_repairs: row.get::<_, i64>(0)? as usize,
                    completed_repairs: row.get::<_, i64>(1)? as usize,
                    abandoned_repairs: row.get::<_, i64>(2)? as usize,
                })
            },
        )
    }

    /// Snapshot of all historical repair cursors and retry counts for stall detection.
    pub fn repair_progress_fingerprint(&self) -> SqlResult<Vec<(String, i64, i64, i64, i64, i64)>> {
        let has_repairs: bool = self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='historical_repairs')",
            [],
            |row| row.get(0),
        )?;
        if !has_repairs {
            return Ok(Vec::new());
        }
        let mut stmt = self.conn.prepare(
            "SELECT repair_id, complete, cursor, seed_cursor, time_cursor, retry_count
             FROM historical_repairs
             WHERE repair_id != 'live-loot-proofs-v1'
             ORDER BY repair_id",
        )?;
        let rows = stmt
            .query_map([], |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                ))
            })?
            .collect::<SqlResult<Vec<_>>>()?;
        Ok(rows)
    }

    /// Stamp `rh_meta.compat_epoch` after verifying `user_version == SCHEMA_VERSION`
    /// and zero pending historical repairs, then run `PRAGMA wal_checkpoint(TRUNCATE)`.
    pub fn stamp_compat_epoch(
        &mut self,
        epoch: u32,
    ) -> Result<(), crate::compat::CompatStampError> {
        self.conn.execute_batch("BEGIN IMMEDIATE")?;
        let tx_result = (|| -> Result<(), crate::compat::CompatStampError> {
            self.conn.execute_batch(crate::compat::RH_META_SCHEMA)?;
            let version: i32 = self
                .conn
                .query_row("PRAGMA user_version", [], |row| row.get(0))?;
            if version != SCHEMA_VERSION {
                return Err(crate::compat::CompatStampError::SchemaVersionMismatch {
                    found: version,
                    expected: SCHEMA_VERSION,
                });
            }
            let summary = self.pending_work()?;
            if !summary.is_complete() {
                return Err(crate::compat::CompatStampError::PendingRepairs {
                    remaining: summary.pending_repairs,
                });
            }
            self.conn.execute(
                "INSERT INTO rh_meta(id, compat_epoch) VALUES (1, ?1)
                 ON CONFLICT(id) DO UPDATE SET compat_epoch = MAX(compat_epoch, excluded.compat_epoch)",
                params![epoch as i64],
            )?;
            Ok(())
        })();
        match tx_result {
            Ok(()) => {
                self.conn.execute_batch("COMMIT")?;
                let _: (i64, i64, i64) =
                    self.conn
                        .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| {
                            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
                        })?;
                Ok(())
            }
            Err(err) => {
                let _ = self.conn.execute_batch("ROLLBACK");
                Err(err)
            }
        }
    }

    /// Clear a `nexused` local row on a fight the boss is now known to have died
    /// in.
    ///
    /// The local player is scored `nexused` only when the map change that closed
    /// the fight found it unfinished (`local_departing && !killed`, see
    /// `CombatTracker::resolve_end_statuses`), so a fight stored as killed can
    /// never carry a `nexused` local row. Such a row was written before its kill
    /// proof arrived -- a bag that proves the boss died in that instance, applied
    /// by [`Self::mark_boss_killed_by_loot`] or [`Self::complete_bosses_from_loot`],
    /// both of which need the local player in the instance to be seen at all. The
    /// departure it recorded therefore did not happen.
    ///
    /// Local rows only: a remote participant can genuinely nexus out of a fight
    /// the group still cleared. Idempotent; deferred maintenance repairs old rows.
    pub fn repair_local_nexus_on_completed_fights(&mut self) -> SqlResult<usize> {
        // Databases predating the status column (and the synthetic schemas the
        // migration tests build) hold no statuses to repair.
        if !self.column_exists("fight_participants", "end_status")?
            || !self.column_exists("fight_participants", "is_local")?
        {
            return Ok(0);
        }
        self.conn.execute(
            "UPDATE fight_participants SET end_status = 'present'
             WHERE is_local = 1 AND end_status = 'nexused'
               AND fight_id IN (SELECT id FROM fights WHERE killed = 1)",
            [],
        )
    }

    /// Group already-recorded fights whose boss belongs to a curated multi-phase
    /// encounter but were stored before that encounter existed in the registry
    /// (so `encounter_run_id IS NULL`).
    ///
    /// Idempotent: only ungrouped curated-member fights with the same trustworthy
    /// evidence required by the v5 migration are touched. A large time gap starts
    /// a fresh run so a recycled seed across sessions cannot merge unrelated clears.
    #[cfg(test)]
    fn backfill_encounter_runs(&mut self) -> SqlResult<()> {
        // Beyond this gap, two same-seed fights are treated as separate runs.
        const RUN_GAP_MS: i64 = 30 * 60 * 1000;

        struct Row {
            id: i64,
            otype: i32,
            dungeon: String,
            seed: i32,
            char_id: i32,
            started: i64,
            ended: i64,
            killed: bool,
        }
        let rows: Vec<Row> = {
            let mut stmt = self.conn.prepare(
                "SELECT id, boss_object_type, dungeon, map_seed, local_char_id, started_at, ended_at, killed
                 FROM fights WHERE encounter_run_id IS NULL ORDER BY map_seed, started_at",
            )?;
            let it = stmt.query_map([], |r| {
                Ok(Row {
                    id: r.get(0)?,
                    otype: r.get(1)?,
                    dungeon: r.get(2)?,
                    seed: r.get(3)?,
                    char_id: r.get(4)?,
                    started: r.get(5)?,
                    ended: r.get(6)?,
                    killed: r.get::<_, i32>(7)? != 0,
                })
            })?;
            it.collect::<SqlResult<Vec<_>>>()?
        };

        struct Run {
            run_id: String,
            enc_id: String,
            dungeon: String,
            ids: Vec<i64>,
            start: i64,
            end: i64,
            killed: bool,
        }
        let mut open: HashMap<(String, i32, String, i32), Run> = HashMap::new();
        let mut runs: Vec<Run> = Vec::new();
        for row in rows {
            // A curated encounter keeps its id so its members fold into one card;
            // any other boss in a groupable dungeon uses the "dungeon_run"
            // sentinel, exactly as it would when recorded live. Hand-written or
            // legacy rows (e.g. realm-spawned Oryx's Castle bosses stored before
            // the canonical-dungeon fix) are thus grouped on open like a fresh run.
            let enc_id = match crate::assets::encounter_for_boss_type(row.otype) {
                Some(enc) => enc.id.to_string(),
                None if super::tracker::is_groupable_dungeon(&row.dungeon) => {
                    "dungeon_run".to_string()
                }
                None => continue,
            };
            if row.char_id == 0
                || row.seed == 0
                || !super::tracker::is_groupable_dungeon(&row.dungeon)
            {
                continue;
            }
            let key = (enc_id.clone(), row.char_id, row.dungeon.clone(), row.seed);
            let start_new = match open.get(&key) {
                Some(r) => row.started - r.end > RUN_GAP_MS,
                None => true,
            };
            if start_new {
                if let Some(prev) = open.remove(&key) {
                    runs.push(prev);
                }
                open.insert(
                    key,
                    Run {
                        run_id: format!(
                            "bf-{}-{}-{}-{:x}",
                            enc_id, row.seed, row.char_id, row.started
                        ),
                        enc_id,
                        dungeon: row.dungeon,
                        ids: vec![row.id],
                        start: row.started,
                        end: row.ended,
                        killed: row.killed,
                    },
                );
            } else {
                let r = open.get_mut(&key).expect("open run exists for key");
                r.ids.push(row.id);
                r.start = r.start.min(row.started);
                r.end = r.end.max(row.ended);
                r.killed |= row.killed;
            }
        }
        runs.extend(open.into_values());
        if runs.is_empty() {
            return Ok(());
        }

        let tx = self.conn.transaction()?;
        for run in &runs {
            tx.execute(
                r#"INSERT OR REPLACE INTO encounter_runs
                   (run_id, encounter_id, dungeon, started_at, ended_at, killed)
                   VALUES (?1, ?2, ?3, ?4, ?5, ?6)"#,
                params![
                    run.run_id,
                    run.enc_id,
                    run.dungeon,
                    run.start,
                    run.end,
                    run.killed as i32
                ],
            )?;
            for id in &run.ids {
                tx.execute(
                    "UPDATE fights SET encounter_id = ?1, encounter_run_id = ?2 WHERE id = ?3",
                    params![run.enc_id, run.run_id, id],
                )?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// Upgrade the schema without running historical data corrections.
    fn migrate(&mut self, from_version: i32) -> SqlResult<()> {
        self.register_legacy_combat_repairs(from_version)?;
        self.conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS encounter_runs (
                run_id TEXT PRIMARY KEY, encounter_id TEXT NOT NULL, dungeon TEXT NOT NULL,
                started_at INTEGER NOT NULL, ended_at INTEGER NOT NULL, killed INTEGER NOT NULL DEFAULT 0);
             CREATE TABLE IF NOT EXISTS stat_awards (
                card_key TEXT PRIMARY KEY, char_id INTEGER NOT NULL,
                lone INTEGER NOT NULL DEFAULT 0, last INTEGER NOT NULL DEFAULT 0);
             CREATE TABLE IF NOT EXISTS dungeon_time_totals (
                dungeon TEXT PRIMARY KEY, total_time_ms INTEGER NOT NULL DEFAULT 0,
                completions INTEGER NOT NULL DEFAULT 0);
             CREATE TABLE IF NOT EXISTS death_broadcasts (
                id INTEGER PRIMARY KEY AUTOINCREMENT, player TEXT NOT NULL,
                killer TEXT NOT NULL DEFAULT '', occurred_at INTEGER NOT NULL);",
        )?;
        for (table, column, definition) in [
            (
                "encounter_runs",
                "live_origin",
                "INTEGER NOT NULL DEFAULT 0",
            ),
            ("fights", "local_char_id", "INTEGER NOT NULL DEFAULT 0"),
            ("fights", "encounter_id", "TEXT"),
            ("fights", "encounter_run_id", "TEXT"),
            ("fights", "boss_group", "TEXT"),
            ("fights", "local_close_calls", "INTEGER NOT NULL DEFAULT 0"),
            ("fights", "aux_member_count", "INTEGER"),
            ("fights", "dungeon_entered_at", "INTEGER"),
            ("fights", "reached_zero", "INTEGER NOT NULL DEFAULT 0"),
            ("fights", "joined_late", "INTEGER NOT NULL DEFAULT 0"),
            ("fights", "spirits", "INTEGER NOT NULL DEFAULT 0"),
            ("fights", "leisurely", "INTEGER NOT NULL DEFAULT 0"),
            ("fights", "shatters_hm", "INTEGER NOT NULL DEFAULT 0"),
            ("fights", "petless", "INTEGER NOT NULL DEFAULT 0"),
            ("fights", "spectral_hm", "INTEGER NOT NULL DEFAULT 0"),
            ("fights", "boss_uptime_ms", "INTEGER NOT NULL DEFAULT 0"),
            ("fights", "boosts", "TEXT"),
            ("fights", "abilities", "TEXT"),
            ("fights", "mods", "TEXT"),
            ("fight_participants", "enchants", "TEXT"),
            (
                "fight_participants",
                "skin_id",
                "INTEGER NOT NULL DEFAULT 0",
            ),
            ("fight_participants", "tex1", "INTEGER NOT NULL DEFAULT 0"),
            ("fight_participants", "tex2", "INTEGER NOT NULL DEFAULT 0"),
            (
                "fight_participants",
                "end_status",
                "TEXT NOT NULL DEFAULT 'present'",
            ),
            (
                "fight_participants",
                "grave_type",
                "INTEGER NOT NULL DEFAULT 0",
            ),
            (
                "fight_participants",
                "pet_type",
                "INTEGER NOT NULL DEFAULT 0",
            ),
            ("fight_participants", "pet_abilities", "TEXT"),
            ("fight_participants", "damage_taken", "INTEGER"),
            ("fight_participants", "damage_taken_provenance", "TEXT"),
            ("fight_participants", "guarded_damage", "INTEGER"),
            ("fight_participants", "guarded_hits", "INTEGER"),
            ("fight_participants", "damage_blocked", "INTEGER"),
            ("fight_participants", "damage_taken_hits", "INTEGER"),
            (
                "fight_participants",
                "summon_damage",
                "INTEGER NOT NULL DEFAULT 0",
            ),
            (
                "fight_participants",
                "summon_hits",
                "INTEGER NOT NULL DEFAULT 0",
            ),
            ("fight_participants", "summons", "TEXT"),
            ("fight_participants", "weapons", "TEXT"),
            (
                "fight_participants",
                "packet_damage",
                "INTEGER NOT NULL DEFAULT 0",
            ),
            (
                "fight_participants",
                "packet_hits",
                "INTEGER NOT NULL DEFAULT 0",
            ),
            ("stat_awards", "most", "INTEGER NOT NULL DEFAULT 0"),
            (
                "death_broadcasts",
                "grave_type",
                "INTEGER NOT NULL DEFAULT 0",
            ),
            (
                "death_broadcasts",
                "processed",
                "INTEGER NOT NULL DEFAULT 0",
            ),
            (
                "death_broadcasts",
                "next_attempt_at",
                "INTEGER NOT NULL DEFAULT 0",
            ),
        ] {
            if !self.column_exists(table, column)? {
                self.conn.execute_batch(&format!(
                    "ALTER TABLE {table} ADD COLUMN {column} {definition};"
                ))?;
            }
        }
        self.create_tables()?;
        self.conn.execute_batch(maintenance::SCHEMA)?;
        if from_version < 73 {
            let has_death_repair_cols = self.column_exists("fight_participants", "end_status")?
                && self.column_exists("fight_participants", "grave_type")?;
            let tx = self.conn.transaction()?;
            if has_death_repair_cols {
                tx.execute_batch(
                    "DROP INDEX IF EXISTS idx_participants_death_repair;
                     CREATE INDEX idx_participants_death_repair
                         ON fight_participants(end_status, grave_type, fight_id)
                         WHERE end_status = 'nexused' AND grave_type = 0;",
                )?;
            }
            tx.execute_batch(
                "DROP INDEX IF EXISTS idx_fight_close_calls_char;
                 CREATE INDEX idx_fight_close_calls_char
                     ON fight_close_calls(char_id, fight_id)
                     WHERE total > 0;
                 CREATE INDEX IF NOT EXISTS idx_fights_boss_started
                     ON fights(boss_object_type, started_at DESC);",
            )?;
            tx.execute_batch(history_cards::SCHEMA)?;
            tx.commit()?;
        }
        self.conn
            .execute_batch(&format!("PRAGMA user_version = {SCHEMA_VERSION}"))?;
        Ok(())
    }

    #[cfg(test)]
    fn migrate_legacy_reference(&mut self, from_version: i32) -> SqlResult<()> {
        if from_version < 2 {
            // v1 -> v2: add the stable local character id (0 for pre-existing rows).
            let tx = self.conn.transaction()?;
            tx.execute(
                "ALTER TABLE fights ADD COLUMN local_char_id INTEGER NOT NULL DEFAULT 0",
                [],
            )?;
            tx.execute_batch("PRAGMA user_version = 2")?;
            tx.commit()?;
        }
        if from_version < 3 {
            // v2 -> v3: multi-phase encounter grouping. Existing rows keep NULL
            // encounter fields and continue to behave as standalone fights.
            let tx = self.conn.transaction()?;
            tx.execute_batch(
                r#"
                ALTER TABLE fights ADD COLUMN encounter_id TEXT;
                ALTER TABLE fights ADD COLUMN encounter_run_id TEXT;
                CREATE TABLE IF NOT EXISTS encounter_runs (
                    run_id TEXT PRIMARY KEY,
                    encounter_id TEXT NOT NULL,
                    dungeon TEXT NOT NULL,
                    started_at INTEGER NOT NULL,
                    ended_at INTEGER NOT NULL,
                    killed INTEGER NOT NULL DEFAULT 0
                );
                CREATE INDEX IF NOT EXISTS idx_fights_run ON fights(encounter_run_id);
                PRAGMA user_version = 3;
                "#,
            )?;
            tx.commit()?;
        }
        if from_version < 4 {
            // v3 -> v4: per-participant equipment enchantments. Legacy rows keep
            // NULL and hydrate as four empty enchant slots.
            let tx = self.conn.transaction()?;
            tx.execute_batch(
                r#"
                ALTER TABLE fight_participants ADD COLUMN enchants TEXT;
                PRAGMA user_version = 4;
                "#,
            )?;
            tx.commit()?;
        }
        if from_version < 5 {
            // v4 -> v5: group every boss of a dungeon instance under one card.
            // Historical fights were grouped per curated encounter (or not at
            // all); re-key trustworthy fights by dungeon instance so an
            // instance's bosses share one run. Runs entirely in-transaction.
            self.migrate_generic_grouping()?;
            self.conn.execute_batch("PRAGMA user_version = 5")?;
        }
        if from_version < 6 {
            // v5 -> v6: prior startup backfills accepted weak evidence and could
            // merge unrelated legacy fights. Remove their synthetic `bf-`
            // assignments, then rebuild all trustworthy runs with the v5 rules.
            let tx = self.conn.transaction()?;
            tx.execute(
                "UPDATE fights SET encounter_id = NULL, encounter_run_id = NULL
                 WHERE encounter_run_id LIKE 'bf-%'",
                [],
            )?;
            tx.execute("DELETE FROM encounter_runs WHERE run_id LIKE 'bf-%'", [])?;
            tx.commit()?;
            self.migrate_generic_grouping()?;
            self.conn.execute_batch(
                "CREATE INDEX IF NOT EXISTS idx_encounter_runs_recent
                 ON encounter_runs(ended_at DESC, started_at DESC);
                 PRAGMA user_version = 6;",
            )?;
        }
        if from_version < 7 {
            // v6 -> v7: persisted boss-group classification for Combat History
            // settings/filters. Add the column, backfill every row
            // from its stored dungeon/boss, then create the lookup index.
            if !self.column_exists("fights", "boss_group")? {
                self.conn
                    .execute_batch("ALTER TABLE fights ADD COLUMN boss_group TEXT;")?;
            }
            self.backfill_boss_groups()?;
            self.conn.execute_batch(
                "CREATE INDEX IF NOT EXISTS idx_fights_group ON fights(boss_group);
                 PRAGMA user_version = 7;",
            )?;
        }
        if from_version < 8 {
            // v7 -> v8: the Biome Minibosses group was split into three Heroes of
            // Oryx tiers, and Beach Bum moved from Adept Encounters
            // to Adept Heroes. Recompute every row's boss_group so historical
            // fights land in the new groups.
            self.reclassify_boss_groups()?;
            self.conn.execute_batch("PRAGMA user_version = 8")?;
        }
        if from_version < 9 {
            // v8 -> v9: store each participant's skin id and dye textures so the
            // DPS breakdown can render skinned/dyed player sprites.
            // Old rows default to 0 (class sprite, no dye).
            let mut batch = String::new();
            if !self.column_exists("fight_participants", "skin_id")? {
                batch.push_str(
                    "ALTER TABLE fight_participants ADD COLUMN skin_id INTEGER NOT NULL DEFAULT 0;",
                );
            }
            if !self.column_exists("fight_participants", "tex1")? {
                batch.push_str(
                    "ALTER TABLE fight_participants ADD COLUMN tex1 INTEGER NOT NULL DEFAULT 0;",
                );
            }
            if !self.column_exists("fight_participants", "tex2")? {
                batch.push_str(
                    "ALTER TABLE fight_participants ADD COLUMN tex2 INTEGER NOT NULL DEFAULT 0;",
                );
            }
            batch.push_str("PRAGMA user_version = 9;");
            self.conn.execute_batch(&batch)?;
        }
        if from_version < 10 {
            // v9 -> v10: member adds of grouped realm encounters whose own
            // object type lacks the encounter's group label (e.g. Pentaract
            // Towers vs. the invisible New Pentaract marker) were classified as
            // ungated and dropped out of every group filter. `boss_group` now
            // falls back to the encounter anchor's group, so recompute every row
            // to make historical encounter fights filterable again.
            self.reclassify_boss_groups()?;
            self.conn.execute_batch("PRAGMA user_version = 10")?;
        }
        if from_version < 11 {
            // v10 -> v11: per-participant death/nexus status. Legacy
            // rows default to "present" (no icon), which is the correct fallback
            // since the status was not recorded before.
            let mut batch = String::new();
            if !self.column_exists("fight_participants", "end_status")? {
                batch.push_str(
                    "ALTER TABLE fight_participants ADD COLUMN end_status TEXT NOT NULL DEFAULT 'present';",
                );
            }
            if !self.column_exists("fight_participants", "grave_type")? {
                batch.push_str(
                    "ALTER TABLE fight_participants ADD COLUMN grave_type INTEGER NOT NULL DEFAULT 0;",
                );
            }
            batch.push_str("PRAGMA user_version = 11;");
            self.conn.execute_batch(&batch)?;
        }
        if from_version < 12 {
            // v11 -> v12: seasonal/special bosses and treasure crates gained
            // their own groups. Reclassify every row so historical
            // special bosses and crates land in the new categories and stay
            // filterable / gateable. Crates remain grouped inside their dungeon
            // cards; the filter hides them at read time when unchecked.
            self.reclassify_boss_groups()?;
            self.conn.execute_batch("PRAGMA user_version = 12")?;
        }
        if from_version < 13 {
            // v12 -> v13: retroactively group historical realm set-piece
            // encounters (Pentaract, Assembled Giant, ...) whose member fights
            // were recorded standalone before realm grouping covered them. New
            // fights already group at write time; this brings history in line.
            self.regroup_realm_encounters()?;
            self.conn.execute_batch("PRAGMA user_version = 13")?;
        }
        if from_version < 14 {
            // v13 -> v14: fold leftover standalone fights in groupable dungeons
            // (notably treasure crates like Sunken Treasure / Infested Chest) into their dungeon instance's card. Older
            // builds recorded these with a NULL run id; new fights already group
            // at write time. This brings history in line.
            self.regroup_dungeon_instances()?;
            self.conn.execute_batch("PRAGMA user_version = 14")?;
        }
        if from_version < 15 {
            // v14 -> v15: reclassify boss groups so historical realm encounters
            // missing their catalog label (New Ghost Ship, whose ObjectID entry
            // ships with empty labels) pick up the curated Adept Encounter
            // override and stop being hidden by every group filter.
            self.reclassify_boss_groups()?;
            self.conn.execute_batch("PRAGMA user_version = 15")?;
        }
        if from_version < 16 {
            // v15 -> v16: add pet columns so newly recorded fights can show each
            // player's pet. Old rows default to no pet. Guarded so a
            // fresh schema (which already has the columns) can re-run migrations.
            if !self.column_exists("fight_participants", "pet_type")? {
                self.conn.execute_batch(
                    "ALTER TABLE fight_participants ADD COLUMN pet_type INTEGER NOT NULL DEFAULT 0;",
                )?;
            }
            if !self.column_exists("fight_participants", "pet_abilities")? {
                self.conn.execute_batch(
                    "ALTER TABLE fight_participants ADD COLUMN pet_abilities TEXT;",
                )?;
            }
            self.conn.execute_batch("PRAGMA user_version = 16;")?;
        }
        if from_version < 17 {
            // v16 -> v17: reclassify boss groups for curated type overrides added
            // for the realm bosses whose ObjectID entry lacks a tier label (Alien
            // Reactor, Killer Bee Nest + Beehemoths, Janus / Stone Guardians, and
            // Slumbering Dragon). Recompute every row so historical fights land in
            // their correct group and stay filterable.
            self.reclassify_boss_groups()?;
            self.conn.execute_batch("PRAGMA user_version = 17")?;
        }
        if from_version < 18 {
            // v17 -> v18: retroactively fold historical Slumbering Dragon fights
            // and their Dragon's Treasure into one realm-grouped card. New fights
            // already group at write time; this brings history in line.
            self.regroup_realm_encounters()?;
            self.conn.execute_batch("PRAGMA user_version = 18")?;
        }
        if from_version < 19 {
            // v18 -> v19: Oryx the Mad God 2 (2354) fought from the realm is the
            // Wine Cellar boss. Relabel historical fights logged as "Realm" to
            // "Wine Cellar" so they classify as Expert dungeon bosses and show
            // the Wine Cellar portal / card, then reclassify and fold them into a
            // Wine Cellar dungeon instance card.
            self.conn.execute(
                "UPDATE fights SET dungeon = 'Wine Cellar'
                 WHERE boss_object_type = 2354 AND dungeon <> 'Wine Cellar'",
                [],
            )?;
            self.reclassify_boss_groups()?;
            self.regroup_dungeon_instances()?;
            self.conn.execute_batch("PRAGMA user_version = 19")?;
        }
        if from_version < 20 {
            // v19 -> v20: Janus the Doorwarden (8200) and the Stone Guardians
            // (3448/3449) fought from the realm belong to Oryx's Castle. Relabel
            // historical fights logged as "Realm" so they classify as Adept
            // dungeon bosses and show the Oryx's Castle portal / card, then
            // reclassify and fold them into a dungeon instance card.
            self.conn.execute(
                "UPDATE fights SET dungeon = 'Oryx''s Castle'
                 WHERE boss_object_type IN (8200, 3448, 3449)
                   AND dungeon <> 'Oryx''s Castle'",
                [],
            )?;
            self.reclassify_boss_groups()?;
            self.regroup_dungeon_instances()?;
            self.conn.execute_batch("PRAGMA user_version = 20")?;
        }
        if from_version < 21 {
            // v20 -> v21: the Satellite Cores in the Alien Invasion dungeons
            // (Malogia / Forax / Untaris / Katalund and their Neo variants) are
            // lootable crates, not dungeon bosses. They are now curated treasure
            // crates; reclassify historical fights so they land in the Treasure
            // crates category.
            self.reclassify_boss_groups()?;
            self.conn.execute_batch("PRAGMA user_version = 21")?;
        }
        if from_version < 22 {
            // v21 -> v22: per-participant damage taken (nullable, plus a
            // provenance marker). Legacy rows keep NULL so the UI shows "-"
            // rather than a false zero.
            let mut batch = String::new();
            if !self.column_exists("fight_participants", "damage_taken")? {
                batch.push_str("ALTER TABLE fight_participants ADD COLUMN damage_taken INTEGER;");
            }
            if !self.column_exists("fight_participants", "damage_taken_provenance")? {
                batch.push_str(
                    "ALTER TABLE fight_participants ADD COLUMN damage_taken_provenance TEXT;",
                );
            }
            batch.push_str("PRAGMA user_version = 22;");
            self.conn.execute_batch(&batch)?;
        }
        if from_version < 23 {
            // v22 -> v23: per-participant "Guarded" damage/hits for Oryx 3.
            // Nullable so legacy rows show "-" rather than 0.
            let mut batch = String::new();
            if !self.column_exists("fight_participants", "guarded_damage")? {
                batch.push_str("ALTER TABLE fight_participants ADD COLUMN guarded_damage INTEGER;");
            }
            if !self.column_exists("fight_participants", "guarded_hits")? {
                batch.push_str("ALTER TABLE fight_participants ADD COLUMN guarded_hits INTEGER;");
            }
            batch.push_str("PRAGMA user_version = 23;");
            self.conn.execute_batch(&batch)?;
        }
        if from_version < 24 {
            // v23 -> v24: Moonlight Village adjustments. The
            // Challenge Gate and MV Easy Dropper are non-boss objects that were
            // tracked as fights before they were curated out; delete those
            // historical rows (and their participants) and drop any run left
            // empty. The MV Fishing Loot objects are now treasure crates;
            // reclassify historical fights so they land in the Treasure crates
            // category (as the Satellite Core reclassification did in v21).
            self.purge_fights_by_type(&[20553, 20577])?;
            self.reclassify_boss_groups()?;
            self.conn.execute_batch("PRAGMA user_version = 24")?;
        }
        if from_version < 25 {
            // v24 -> v25: more encounter minion spam. Well of Souls
            // Skeleton (Possessed Skeleton), Lich King Grave, Flying Behemoth
            // Tornado, Sentient Monolith Protector, and Aerial Warship Crew are
            // label-less adds that were tracked as their own fights before being
            // curated out; purge those historical rows and recompute run spans.
            self.purge_fights_by_type(&[16933, 16971, 34462, 34587, 51077])?;
            self.conn.execute_batch("PRAGMA user_version = 25")?;
        }
        if from_version < 26 {
            // v25 -> v26: Angry Hornets are Hornet's Nest adds now curated out and
            // aggregated into the Nest's card. Unlike the label-less
            // spam purged above, an Angry Hornet is a Hornet's Nest encounter
            // member, so fold historical standalone rows into the Nest's realm
            // encounter run instead of deleting them.
            self.regroup_realm_encounters()?;
            self.conn.execute_batch("PRAGMA user_version = 26")?;
        }
        if from_version < 27 {
            // v26 -> v27: Legion Missionary Holy/Chaos Orbs are Beacon Guardian
            // adds now curated out and aggregated into the Missionary's card.
            // Like the Angry Hornets, they are encounter members, so
            // fold historical standalone orb/boss rows into the Legion Missionary
            // realm encounter run instead of deleting them.
            self.regroup_realm_encounters()?;
            self.conn.execute_batch("PRAGMA user_version = 27")?;
        }
        if from_version < 28 {
            // v27 -> v28: per-participant "Damage blocked" (the "Mell stat"): damage negated by defense and other post-defense
            // mitigation, local player only. Nullable so legacy rows show "-"
            // rather than a false zero.
            let mut batch = String::new();
            if !self.column_exists("fight_participants", "damage_blocked")? {
                batch.push_str("ALTER TABLE fight_participants ADD COLUMN damage_blocked INTEGER;");
            }
            batch.push_str("PRAGMA user_version = 28;");
            self.conn.execute_batch(&batch)?;
        }
        if from_version < 29 {
            // v28 -> v29: Adult Baneserpent head/neck/telegraph segments share the DisplayId "Adult Baneserpent" but carry no boss
            // labels; a lingering segment fought without the real body (34456) in
            // view was tracked as a spurious "Escaped" card. Now curated out, so
            // purge those historical non-body rows (the body's cards stay).
            self.purge_fights_by_type(&[34457, 34458, 34459, 34467, 34468, 34469, 34474])?;
            self.conn.execute_batch("PRAGMA user_version = 29")?;
        }
        if from_version < 30 {
            // v29 -> v30: the Goblin Patriarch Adept Encounter's "Goblin Villager"
            // minions (34552, 34556) carry no boss labels but event-scale above
            // the HP fallback, so they were tracked as spurious cards. Now curated
            // out; purge those historical rows and recompute run spans.
            self.purge_fights_by_type(&[34552, 34556])?;
            self.conn.execute_batch("PRAGMA user_version = 30")?;
        }
        if from_version < 31 {
            // v30 -> v31: the Rat Extermination minigame's City Rat minions
            // (18000, 18003, 18047, 18049) carry no boss labels but event-scale
            // above the HP fallback, so they were tracked as spurious cards. Now
            // curated out; purge those historical rows and recompute run spans.
            // Only the Mammoth City Rat (18007) stays tracked.
            self.purge_fights_by_type(&[18000, 18003, 18047, 18049])?;
            self.conn.execute_batch("PRAGMA user_version = 31")?;
        }
        if from_version < 32 {
            // v31 -> v32: rename the Marble Colossus survival-phase segment labels
            // from "First Coming" / "Second Coming" to "Pre-survival" /
            // "Post-survival" on historical records so old cards match the new
            // naming.
            self.conn.execute(
                "UPDATE fights SET boss_name = 'Marble Colossus (Pre-survival)' \
                 WHERE boss_name = 'Marble Colossus (First Coming)'",
                [],
            )?;
            self.conn.execute(
                "UPDATE fights SET boss_name = 'Marble Colossus (Post-survival)' \
                 WHERE boss_name = 'Marble Colossus (Second Coming)'",
                [],
            )?;
            self.conn.execute_batch("PRAGMA user_version = 32")?;
        }
        if from_version < 33 {
            // v32 -> v33: more Rat Extermination minigame minions leak past the HP
            // fallback with no boss labels (Small Rat 18001, Medium Rat 18002/18048,
            // Golden Rat 18050), tracked as spurious cards. Now curated out; purge
            // those historical rows and recompute run spans. Only the Mammoth Rat
            // (18007) stays tracked.
            self.purge_fights_by_type(&[18001, 18002, 18048, 18050])?;
            self.conn.execute_batch("PRAGMA user_version = 33")?;
        }
        if from_version < 34 {
            // v33 -> v34: three loot crates were mis-tracked. DS Master Rat Box
            // (46404) shipped with MINIBOSS/BOSSFIGHT labels so it logged as a
            // miniboss; the Ruins Lamp / Magic Lamp (28867) and DS Golden Rat
            // (29023) are minion loot piñatas. All three are now curated treasure
            // crates, so recompute every fight's group to move existing rows into
            // the Treasure crates category.
            self.reclassify_boss_groups()?;
            self.conn.execute_batch("PRAGMA user_version = 34")?;
        }
        if from_version < 35 {
            // v34 -> v35: add the per-fight local close-call counter.
            // Existing rows predate the feature, so they default to 0.
            if !self.column_exists("fights", "local_close_calls")? {
                self.conn.execute_batch(
                    "ALTER TABLE fights ADD COLUMN local_close_calls INTEGER NOT NULL DEFAULT 0;",
                )?;
            }
            self.conn.execute_batch("PRAGMA user_version = 35")?;
        }
        if from_version < 36 {
            // v35 -> v36: ledger for the lifetime "Lone fighter" / "Last hero
            // standing" awards. Kept independent of `fights` (no FK) so a card
            // deletion never revokes an award, and each card is counted once.
            self.conn.execute_batch(
                "CREATE TABLE IF NOT EXISTS stat_awards (
                    card_key TEXT PRIMARY KEY,
                    char_id INTEGER NOT NULL,
                    lone INTEGER NOT NULL DEFAULT 0,
                    last INTEGER NOT NULL DEFAULT 0
                );",
            )?;
            self.conn.execute_batch("PRAGMA user_version = 36")?;
        }
        if from_version < 37 {
            // v36 -> v37: extend the award ledger with the lifetime "Most damage
            // taken" tally. Older ledgers add the column defaulting to 0; the next
            // reconcile backfills it from history.
            if !self.column_exists("stat_awards", "most")? {
                self.conn.execute_batch(
                    "ALTER TABLE stat_awards ADD COLUMN most INTEGER NOT NULL DEFAULT 0;",
                )?;
            }
            self.conn.execute_batch("PRAGMA user_version = 37")?;
        }
        if from_version < 38 {
            // v37 -> v38: the Spectral Penitentiary CellBranch tutorial objects
            // (24454-24459) and the Administration Turret (24061) are label-less
            // Characters that clear the HP fallback, so they were tracked as
            // spurious cards before being curated out. Purge those historical
            // rows and recompute run spans.
            self.purge_fights_by_type(&[24061, 24454, 24455, 24456, 24457, 24458, 24459])?;
            self.conn.execute_batch("PRAGMA user_version = 38")?;
        }
        if from_version < 39 {
            // v38 -> v39: aggregated aux summary rows (Spectral Key, Overseer
            // Eyesmall, ...) now carry a distinct-member count so the row can show
            // "xN". Nullable; legacy and non-aux rows stay NULL.
            if !self.column_exists("fights", "aux_member_count")? {
                self.conn
                    .execute_batch("ALTER TABLE fights ADD COLUMN aux_member_count INTEGER;")?;
            }
            self.conn.execute_batch("PRAGMA user_version = 39")?;
        }
        if from_version < 40 {
            // v39 -> v40: re-purge the Administration Turret (24061) and CellBranch
            // tutorial objects (24454-24459). The v38 purge gained the turret type
            // after some databases had already advanced past v38, so those rows
            // survived; this migration guarantees the removal runs once for them.
            self.purge_fights_by_type(&[24061, 24454, 24455, 24456, 24457, 24458, 24459])?;
            self.conn.execute_batch("PRAGMA user_version = 40")?;
        }
        if from_version < 41 {
            // v40 -> v41: SpecPen branch-door / cell / floor switches and the
            // Gretch-branch gravestones are label-less Characters that cleared the
            // HP fallback and logged as spurious cards before being curated out.
            // Purge those historical rows and recompute run spans. The Doctor
            // Lobotomik "Sentipede" head/segment rows are intentionally NOT purged:
            // the display-time aux collapse folds them into one head row while
            // keeping their damage, so deleting them would lose that damage.
            self.purge_fights_by_type(&[
                23708, 23747, 23840, 23932, 24412, 44354, 44355, 44356, 44357, 44358, 44359, 44360,
                44361,
            ])?;
            self.conn.execute_batch("PRAGMA user_version = 41")?;
        }
        if from_version < 42 {
            // v41 -> v42: record when the local player entered a dungeon instance
            // so the encounter card can measure total dungeon time from entry to
            // the final boss death instead of from first boss engagement. Legacy
            // rows keep NULL and fall back to the earliest phase start.
            if !self.column_exists("fights", "dungeon_entered_at")? {
                self.conn
                    .execute_batch("ALTER TABLE fights ADD COLUMN dungeon_entered_at INTEGER;")?;
            }
            self.conn.execute_batch("PRAGMA user_version = 42")?;
        }
        if from_version < 43 {
            // v42 -> v43: running per-dungeon time counter, independent of the
            // Combat History tracked-boss toggles. Accumulates time spent per
            // dungeon instance (entry -> final boss death when killed, else entry
            // -> exit for runs the player left/died in), surfaced in Trophy Hall.
            self.conn.execute_batch(
                r#"CREATE TABLE IF NOT EXISTS dungeon_time_totals (
                    dungeon TEXT PRIMARY KEY,
                    total_time_ms INTEGER NOT NULL DEFAULT 0,
                    completions INTEGER NOT NULL DEFAULT 0
                );"#,
            )?;
            // One-time backfill from existing Combat History so users without a
            // RealmShark export still see time totals instead of a wall of zeros.
            self.backfill_dungeon_time_totals()?;
            self.conn.execute_batch("PRAGMA user_version = 43")?;
        }
        if from_version < 44 {
            // v43 -> v44: Alien Reactor Adept (56341) and Veteran (56342) were
            // reclassified from Adept/Veteran Encounters to Adept/Veteran Heroes
            // of Oryx. Recompute stored fights so legacy runs match the new
            // grouping in Combat History filters and tracking settings.
            self.reclassify_boss_groups()?;
            self.conn.execute_batch("PRAGMA user_version = 44")?;
        }
        if from_version < 45 {
            // v44 -> v45: persist solo HP-gap reconciliation evidence on new
            // fights. `reached_zero` (boss HP truly hit 0) and `joined_late`
            // (local player arrived mid-fight) let a future migration safely
            // reconcile stored runs. Existing rows predate the signals and stay
            // as-is (forward-only); they default to 0.
            if !self.column_exists("fights", "reached_zero")? {
                self.conn.execute_batch(
                    "ALTER TABLE fights ADD COLUMN reached_zero INTEGER NOT NULL DEFAULT 0;",
                )?;
            }
            if !self.column_exists("fights", "joined_late")? {
                self.conn.execute_batch(
                    "ALTER TABLE fights ADD COLUMN joined_late INTEGER NOT NULL DEFAULT 0;",
                )?;
            }
            self.conn.execute_batch("PRAGMA user_version = 45")?;
        }
        if from_version < 46 {
            // v45 -> v46: relabel legacy Marble Colossus cards whose survival
            // split never fired (an observed heal-back HP tick was culled), so
            // the whole fight was stored as a single "(Pre-survival)" segment.
            // Retroactive splitting is impossible from stored aggregates, so we
            // just drop the misleading suffix on high-confidence collapsed
            // full-kills: type 45073, seen from full HP, no "(Post-survival)"
            // sibling in the run, and -- the decisive signal -- the local player
            // SURVIVED to the kill (end_status = 'present'). A survived kill spans
            // both phases, so the collapsed card really is the whole fight. A
            // death / nexus in either phase (end_status 'died' / 'nexused') keeps
            // the "(Pre-survival)" label: that run was abandoned, not completed.
            // Idempotent (the suffix is gone after one run). Guarded on the
            // end_status column, which every real DB has had since v11; the
            // check only skips artificial minimal-schema fixtures in tests.
            if self.column_exists("fight_participants", "end_status")? {
                self.conn.execute_batch(
                    "UPDATE fights
                     SET boss_name = substr(boss_name, 1, length(boss_name) - length(' (Pre-survival)'))
                     WHERE boss_object_type = 45073
                       AND killed = 1
                       AND boss_start_hp = boss_max_hp
                       AND boss_name LIKE '% (Pre-survival)'
                       AND encounter_run_id IS NOT NULL
                       AND EXISTS (
                         SELECT 1 FROM fight_participants p
                         WHERE p.fight_id = fights.id
                           AND fights.local_object_id != 0
                           AND p.object_id = fights.local_object_id
                           AND p.end_status = 'present')
                       AND NOT EXISTS (
                         SELECT 1 FROM fights f2
                         WHERE f2.encounter_run_id = fights.encounter_run_id
                           AND f2.boss_name LIKE '% (Post-survival)');",
                )?;
            }
            self.conn.execute_batch("PRAGMA user_version = 46")?;
        }
        if from_version < 47 {
            // v46 -> v47: Legacy The Shatters and Legacy Woodland Labyrinth were
            // brought back this season. Their "Retro" arena mobs all cleared the
            // HP fallback and bloated the dungeon cards. Only the real bosses are
            // tracked now (Shatters: Forgotten Sentinel, Twilight Archmage +
            // aux-folded Blizzard/Inferno, and the King 52560; Woodland: the three
            // Megamoth forms), so purge every curated-out Retro entity from stored
            // runs and recompute run spans. Blizzard/Inferno (52563/52564) are
            // kept: they fold into the Twilight Archmage card as aux rows at
            // display time. The King (52560) is a real boss and must NOT be
            // purged. The Megamoth forms are kept and re-anchored on the final
            // Murderous Megamoth by the display-time grouping.
            self.purge_fights_by_type(&[
                // Legacy The Shatters trash.
                52513, 52522, 52531, 52532, 52533, 52534, 52535, 52536, 52537, 52538, 52539, 52540,
                52541, 52542, 52543, 52544, 52545, 52546, 52547, 52548, 52549, 52550, 52551, 52552,
                52553, 52554, 52555, 52558, 52559, 52562, 52568, 52569, 52570, 52571, 52572, 52573,
                52574, 52575, 52579, 52580, 52581, 52582, 52583, 52584, 52585, 52590, 52591, 52592,
                // Legacy Woodland Labyrinth trash.
                52653, 52654, 52655, 52657, 52658, 52659, 52660,
            ])?;
            self.conn.execute_batch("PRAGMA user_version = 47")?;
        }
        if from_version < 48 {
            // v47 -> v48: Towering Perfection (Sprite Forest realm event) is now a
            // curated realm-grouped encounter -- its core (47909) and the Lower /
            // Upper Imperfection segments (47916 / 47917) fold into one
            // "Towering Perfection" card. Historically each logged as its own
            // standalone card. Regroup folds them into a shared run, latching the
            // run's `killed` from any observed core kill. (Loot-based completion
            // for escaped runs is applied live only; the combat DB has no loot
            // data to backfill it from.)
            self.regroup_realm_encounters()?;
            self.conn.execute_batch("PRAGMA user_version = 48")?;
        }
        if from_version < 49 {
            // v48 -> v49: two Combat History tracking cleanups plus a Towering
            // Perfection fold.
            // 1. Cube Deity's respawnable swarming adds (Deity Overseer 47928,
            //    Deity Defender 47929) and Ravenous Rot's last-phase tentacles
            //    (Ravenous Rot Overgrowth 16993) are no longer tracked -- only the
            //    main bosses (Cube Deity 47927, Ravenous Rot 16990) are. Purge the
            //    historical add cards.
            self.purge_fights_by_type(&[16993, 47928, 47929])?;
            // 2. Towering Perfection's four Toppled Cube segments (44894 / 44895 /
            //    47914 / 47915) are now curated members of the realm-grouped
            //    encounter. Re-run the realm regroup so their historical
            //    standalone cards fold into the existing "Towering Perfection"
            //    runs (the regroup pre-seeds existing runs to avoid duplicates).
            self.regroup_realm_encounters()?;
            self.conn.execute_batch("PRAGMA user_version = 49")?;
        }
        if from_version < 50 {
            // v49 -> v50: the Galleon Admiral (34465) is a Bilgewater's Galleon
            // add, not its own boss -- only Bilgewater's Galleon is tracked. Purge
            // the historical add cards.
            self.purge_fights_by_type(&[34465])?;
            self.conn.execute_batch("PRAGMA user_version = 50")?;
        }
        if from_version < 51 {
            // v50 -> v51: per-fight Moonlight Village spirit count. Each spirit
            // released at the end of a dance/Umi phase is one `MV Total Counter`
            // object; the run total drives the dungeon's loot tier. Legacy rows
            // default to 0 (the count was never captured for them).
            if !self.column_exists("fights", "spirits")? {
                self.conn.execute_batch(
                    "ALTER TABLE fights ADD COLUMN spirits INTEGER NOT NULL DEFAULT 0;",
                )?;
            }
            self.conn.execute_batch("PRAGMA user_version = 51")?;
        }
        if from_version < 52 {
            // v51 -> v52: whether the fight was played in Moonlight Village's
            // Leisurely Mode (a Tofu Delicacy was consumed), which shortens the
            // dance phases and reduces the loot. Legacy rows default to 0 (the
            // mode was never captured for them).
            if !self.column_exists("fights", "leisurely")? {
                self.conn.execute_batch(
                    "ALTER TABLE fights ADD COLUMN leisurely INTEGER NOT NULL DEFAULT 0;",
                )?;
            }
            self.conn.execute_batch("PRAGMA user_version = 52")?;
        }
        if from_version < 53 {
            // v52 -> v53: whether the fight was a Shatters hard-mode variant. The
            // mode is unlocked by destroying the Stone Idol / The Source, which
            // rename The Bridge Sentinel, the Twilight Archmage and the Forgotten
            // King. Legacy rows default to 0 (the mode was never captured).
            if !self.column_exists("fights", "shatters_hm")? {
                self.conn.execute_batch(
                    "ALTER TABLE fights ADD COLUMN shatters_hm INTEGER NOT NULL DEFAULT 0;",
                )?;
            }
            self.conn.execute_batch("PRAGMA user_version = 53")?;
        }
        if from_version < 54 {
            // v53 -> v54: the game ships The Shattered Queen's object with no
            // display name, so rows recorded for her carry the internal
            // "Shatters A22" the catalog falls back to. Rename them to the name
            // the card shows now (see `object_name_override`).
            self.conn.execute(
                "UPDATE fights SET boss_name = ?1 WHERE boss_object_type = ?2 AND boss_name <> ?1",
                params![
                    crate::assets::object_name_override(crate::assets::SHATTERS_QUEEN_TYPE)
                        .unwrap_or("The Shattered Queen"),
                    crate::assets::SHATTERS_QUEEN_TYPE
                ],
            )?;
            self.conn.execute_batch("PRAGMA user_version = 54")?;
        }
        if from_version < 55 {
            // v54 -> v55: whether the local player took Moonlight Village's
            // Challenge Mode (they attacked the Challenge Gate, which pet-stasises
            // them for the run). The card labels such a run "Petless". Legacy rows
            // default to 0 (the mode was never captured).
            if !self.column_exists("fights", "petless")? {
                self.conn.execute_batch(
                    "ALTER TABLE fights ADD COLUMN petless INTEGER NOT NULL DEFAULT 0;",
                )?;
            }
            self.conn.execute_batch("PRAGMA user_version = 55")?;
        }
        if from_version < 56 {
            // v55 -> v56: whether a Spectral Penitentiary fight was hard mode,
            // which the dungeon is when Soulwarden Murcian's row is (both
            // mini-bosses cleared every objective and taunted). Legacy rows
            // default to 0 (the mode was never captured).
            if !self.column_exists("fights", "spectral_hm")? {
                self.conn.execute_batch(
                    "ALTER TABLE fights ADD COLUMN spectral_hm INTEGER NOT NULL DEFAULT 0;",
                )?;
            }
            self.conn.execute_batch("PRAGMA user_version = 56")?;
        }
        if from_version < 57 {
            // v56 -> v57: no schema change. The bump re-runs the open-time repair
            // passes on databases written before Mark bags were trusted as proof a
            // main boss died, so runs already stored as Escaped get repaired on
            // the next open (see `complete_bosses_from_loot`).
            self.conn.execute_batch("PRAGMA user_version = 57")?;
        }
        if from_version < 58 {
            // v57 -> v58: no schema change. The same repair now also trusts the
            // guaranteed bag of a boss that drops no Mark (the Head of Shaitan), so
            // bumping re-runs it and fixes fights already stored as Escaped.
            self.conn.execute_batch("PRAGMA user_version = 58")?;
        }
        if from_version < 59 {
            // v58 -> v59: relabel legacy realm-recorded Janus the Doorwarden and
            // Stone Guardian fights as "Oryx's Castle". These bosses are
            // realm-spawned but belong to Oryx's Castle; the canonical-dungeon
            // table only covered the classic object ids, so the Season 31 reskins
            // (46385/46390/46391) were stored under the raw realm map name and
            // never classified or grouped with the dungeon. Fixing the table only
            // affects new records, so repair the already-stored rows here.
            self.conn.execute_batch(
                "UPDATE fights SET dungeon = 'Oryx''s Castle'
                 WHERE dungeon = 'Realm'
                   AND boss_object_type IN (8200, 3448, 3449, 46385, 46390, 46391);",
            )?;
            // Rebuild the synthetic `bf-` runs so they pick up the widened
            // grouping rule (non-curated bosses in a groupable dungeon now group
            // under "dungeon_run", like a live run) and the seed/char-scoped run
            // id that prevents two instances from colliding. Live
            // "{nonce}-{counter}" ids are authoritative and left untouched; the
            // backfill that runs right after migration rebuilds these.
            let tx = self.conn.transaction()?;
            tx.execute(
                "UPDATE fights SET encounter_id = NULL, encounter_run_id = NULL
                 WHERE encounter_run_id LIKE 'bf-%'",
                [],
            )?;
            tx.execute("DELETE FROM encounter_runs WHERE run_id LIKE 'bf-%'", [])?;
            tx.commit()?;
            self.conn.execute_batch("PRAGMA user_version = 59")?;
        }
        if from_version < 60 {
            // v59 -> v60: relabel the remaining realm-locked dungeon bosses now
            // that the canonical-dungeon table covers the reskinned Oryx the Mad
            // God 1 / 2 (Oryx's Chamber / Wine Cellar). Idempotent, so re-running
            // over rows v59 already fixed is harmless.
            self.conn.execute_batch(
                "UPDATE fights SET dungeon = 'Oryx''s Chamber'
                     WHERE dungeon = 'Realm' AND boss_object_type = 45973;
                 UPDATE fights SET dungeon = 'Wine Cellar'
                     WHERE dungeon = 'Realm' AND boss_object_type = 28989;",
            )?;
            self.conn.execute_batch("PRAGMA user_version = 60")?;
        }
        if from_version < 61 {
            // v60 -> v61: the death broadcasts we observe. Persisting them lets a
            // death that was confirmed after the battle containing it was already
            // written still be applied to that battle (concurrent phases are
            // recorded up to a few hundred ms apart, so a burst of deaths at the
            // end of a fight can land in the gap), and keeps the raw signal around
            // for diagnosing a death that was never captured. No historical rows
            // are touched: nothing was stored before this version.
            self.conn.execute_batch(
                r#"
                CREATE TABLE IF NOT EXISTS death_broadcasts (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    player TEXT NOT NULL,
                    killer TEXT NOT NULL DEFAULT '',
                    occurred_at INTEGER NOT NULL
                );
                CREATE INDEX IF NOT EXISTS idx_death_broadcasts_time
                    ON death_broadcasts(occurred_at);
                PRAGMA user_version = 61;
                "#,
            )?;
        }
        if from_version < 62 {
            // v61 -> v62: per-fight boss uptime and the summon/pet split on each
            // participant. Uptime is the time the boss was both vulnerable and
            // taking damage, so damage-per-minute can divide by actual fight
            // uptime instead of wall-clock duration; 0 on legacy rows means
            // "unknown", and consumers fall back to the whole duration. The split
            // keeps pet damage out of the owner's per-hit average and per-loadout
            // buckets while still counting it in the owner's totals.
            if !self.column_exists("fights", "boss_uptime_ms")? {
                self.conn.execute_batch(
                    "ALTER TABLE fights ADD COLUMN boss_uptime_ms INTEGER NOT NULL DEFAULT 0;",
                )?;
            }
            if !self.column_exists("fight_participants", "damage_taken_hits")? {
                self.conn.execute_batch(
                    "ALTER TABLE fight_participants ADD COLUMN damage_taken_hits INTEGER;",
                )?;
            }
            if !self.column_exists("fight_participants", "summon_damage")? {
                self.conn.execute_batch(
                    "ALTER TABLE fight_participants ADD COLUMN summon_damage INTEGER NOT NULL DEFAULT 0;",
                )?;
            }
            if !self.column_exists("fight_participants", "summon_hits")? {
                self.conn.execute_batch(
                    "ALTER TABLE fight_participants ADD COLUMN summon_hits INTEGER NOT NULL DEFAULT 0;",
                )?;
            }
            if !self.column_exists("fight_participants", "summons")? {
                self.conn
                    .execute_batch("ALTER TABLE fight_participants ADD COLUMN summons TEXT;")?;
            }
            self.conn.execute_batch("PRAGMA user_version = 62")?;
        }
        if from_version < 63 {
            // v62 -> v63: the local player's "My Performance" detail -- the boost
            // windows observed on them, their ability activations, and their damage
            // split per weapon. All three are JSON blobs (mirroring how enchants and
            // summons are stored); NULL/absent on legacy rows means "not recorded".
            if !self.column_exists("fights", "boosts")? {
                self.conn
                    .execute_batch("ALTER TABLE fights ADD COLUMN boosts TEXT;")?;
            }
            if !self.column_exists("fights", "abilities")? {
                self.conn
                    .execute_batch("ALTER TABLE fights ADD COLUMN abilities TEXT;")?;
            }
            if !self.column_exists("fight_participants", "weapons")? {
                self.conn
                    .execute_batch("ALTER TABLE fight_participants ADD COLUMN weapons TEXT;")?;
            }
            self.conn.execute_batch("PRAGMA user_version = 63")?;
        }
        if from_version < 64 {
            // v63 -> v64: split local damage packets away from the self-computed
            // weapon rows. The weapon rows are reconstructed from the player's own
            // shot packets; a figure the server reported for them directly (an
            // ability, DoT or proc) is a different thing and must not be presented as
            // a weapon's contribution, so it gets its own total.
            if !self.column_exists("fight_participants", "packet_damage")? {
                self.conn.execute_batch(
                    "ALTER TABLE fight_participants ADD COLUMN packet_damage INTEGER NOT NULL DEFAULT 0;",
                )?;
            }
            if !self.column_exists("fight_participants", "packet_hits")? {
                self.conn.execute_batch(
                    "ALTER TABLE fight_participants ADD COLUMN packet_hits INTEGER NOT NULL DEFAULT 0;",
                )?;
            }
            self.conn.execute_batch("PRAGMA user_version = 64")?;
        }
        if from_version < 65 {
            // v64 -> v65: make death-broadcast repair incremental. Only rows this
            // pass has not already applied (or given up on) are candidates, so a
            // long-lived session no longer replays every historical broadcast on
            // every tick. The status/grave index turns the candidate lookup into
            // an index scan instead of a participant-table scan per broadcast.
            if !self.column_exists("death_broadcasts", "processed")? {
                self.conn.execute_batch(
                    "ALTER TABLE death_broadcasts ADD COLUMN processed INTEGER NOT NULL DEFAULT 0;",
                )?;
            }
            self.conn.execute_batch(
                r#"
                CREATE INDEX IF NOT EXISTS idx_death_broadcasts_unprocessed
                    ON death_broadcasts(processed, occurred_at);
                "#,
            )?;
            // Very old test/legacy schemas predate `end_status`; the index is
            // optional and must not block their migration.
            if self.column_exists("fight_participants", "end_status")?
                && self.column_exists("fight_participants", "grave_type")?
            {
                self.conn.execute_batch(
                    "CREATE INDEX IF NOT EXISTS idx_participants_death_repair
                        ON fight_participants(end_status, grave_type, fight_id);",
                )?;
            }
            self.conn.execute_batch("PRAGMA user_version = 65")?;
        }
        if from_version < 66 {
            self.conn.execute_batch(
                "CREATE INDEX IF NOT EXISTS idx_fights_ended ON fights(ended_at, started_at);
                 PRAGMA user_version = 66;",
            )?;
        }
        if from_version < 67 {
            let tx = self.conn.transaction()?;
            tx.execute_batch(
                "CREATE INDEX IF NOT EXISTS idx_fights_loot_link
                    ON fights(map_seed, boss_object_type, killed, ended_at, started_at);
                 PRAGMA user_version = 67;",
            )?;
            tx.commit()?;
        }
        if from_version < 70 {
            let has_retry_time = self.column_exists("death_broadcasts", "next_attempt_at")?;
            let has_mods = self.column_exists("fights", "mods")?;
            let tx = self.conn.transaction()?;
            if !has_mods {
                tx.execute_batch("ALTER TABLE fights ADD COLUMN mods TEXT;")?;
            }
            if !has_retry_time {
                tx.execute_batch(
                    "ALTER TABLE death_broadcasts ADD COLUMN next_attempt_at INTEGER NOT NULL DEFAULT 0;",
                )?;
            }
            tx.execute_batch(maintenance::SCHEMA)?;
            tx.execute_batch("PRAGMA user_version = 70")?;
            tx.commit()?;
        }
        if from_version < 73 {
            let has_death_repair_cols = self.column_exists("fight_participants", "end_status")?
                && self.column_exists("fight_participants", "grave_type")?;
            let tx = self.conn.transaction()?;
            if has_death_repair_cols {
                tx.execute_batch(
                    "DROP INDEX IF EXISTS idx_participants_death_repair;
                     CREATE INDEX idx_participants_death_repair
                         ON fight_participants(end_status, grave_type, fight_id)
                         WHERE end_status = 'nexused' AND grave_type = 0;",
                )?;
            }
            tx.execute_batch(
                "DROP INDEX IF EXISTS idx_fight_close_calls_char;
                 CREATE INDEX idx_fight_close_calls_char
                     ON fight_close_calls(char_id, fight_id)
                     WHERE total > 0;
                 CREATE INDEX IF NOT EXISTS idx_fights_boss_started
                     ON fights(boss_object_type, started_at DESC);",
            )?;
            tx.execute_batch(history_cards::SCHEMA)?;
            tx.execute_batch("PRAGMA user_version = 73")?;
            tx.commit()?;
        }
        if from_version < 75 {
            // v74 -> v75: historical standalone Jewel Angler (34520) rows fold
            // into their Sunken Treasure (34519) encounter card instead of
            // being deleted.
            self.regroup_sunken_treasure_rows()?;
            self.conn.execute_batch("PRAGMA user_version = 75")?;
        }
        Ok(())
    }

    /// Seed `dungeon_time_totals` from the existing fight history. Grouped runs
    /// contribute their full span (`encounter_runs`); standalone dungeon fights
    /// (no curated encounter) contribute individually. Realm / hubs are excluded.
    /// Legacy runs measured time from first boss engagement rather than dungeon
    /// entry, so these totals are a lower bound -- still far better than zeros.
    #[cfg(test)]
    fn backfill_dungeon_time_totals(&self) -> SqlResult<()> {
        // dungeon -> (total_time_ms, completions)
        let mut totals: HashMap<String, (i64, i64)> = HashMap::new();

        let mut add = |dungeon: String, started: i64, ended: i64, killed: i64| {
            if !super::tracker::is_groupable_dungeon(&dungeon) {
                return;
            }
            let elapsed = (ended - started).max(0);
            if elapsed <= 0 {
                return;
            }
            let entry = totals.entry(dungeon).or_insert((0, 0));
            entry.0 += elapsed;
            entry.1 += (killed != 0) as i64;
        };

        {
            let mut stmt = self
                .conn
                .prepare("SELECT dungeon, started_at, ended_at, killed FROM encounter_runs")?;
            let rows = stmt.query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, i64>(2)?,
                    r.get::<_, i64>(3)?,
                ))
            })?;
            for row in rows {
                let (dungeon, started, ended, killed) = row?;
                add(dungeon, started, ended, killed);
            }
        }
        {
            let mut stmt = self.conn.prepare(
                "SELECT dungeon, started_at, ended_at, killed FROM fights WHERE encounter_id IS NULL",
            )?;
            let rows = stmt.query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, i64>(2)?,
                    r.get::<_, i64>(3)?,
                ))
            })?;
            for row in rows {
                let (dungeon, started, ended, killed) = row?;
                add(dungeon, started, ended, killed);
            }
        }

        for (dungeon, (time_ms, completions)) in totals {
            self.conn.execute(
                r#"INSERT INTO dungeon_time_totals (dungeon, total_time_ms, completions)
                   VALUES (?1, ?2, ?3)
                   ON CONFLICT(dungeon) DO UPDATE SET
                       total_time_ms = total_time_ms + excluded.total_time_ms,
                       completions = completions + excluded.completions"#,
                params![dungeon, time_ms, completions],
            )?;
        }
        Ok(())
    }

    /// Retroactively fold historical realm-grouped encounter fights
    /// into shared encounter runs so multi-part realm bosses (Pentaract towers,
    /// Assembled Giant parts, ...) show as one card instead of several. Only
    /// touches currently-standalone fights (`encounter_run_id IS NULL`) that map
    /// to a realm-grouped encounter outside a groupable dungeon, keyed by
    /// (character, map seed, encounter) with a time-gap split.
    #[cfg(test)]
    fn regroup_realm_encounters(&mut self) -> SqlResult<()> {
        const RUN_GAP_MS: i64 = 30 * 60 * 1000;

        struct Row {
            id: i64,
            otype: i32,
            dungeon: String,
            seed: i32,
            char_id: i32,
            started: i64,
            ended: i64,
            killed: bool,
        }
        let rows: Vec<Row> = {
            let mut stmt = self.conn.prepare(
                "SELECT id, boss_object_type, dungeon, map_seed, local_char_id,
                        started_at, ended_at, killed
                 FROM fights WHERE encounter_run_id IS NULL ORDER BY started_at, id",
            )?;
            let it = stmt.query_map([], |r| {
                Ok(Row {
                    id: r.get(0)?,
                    otype: r.get(1)?,
                    dungeon: r.get(2)?,
                    seed: r.get(3)?,
                    char_id: r.get(4)?,
                    started: r.get(5)?,
                    ended: r.get(6)?,
                    killed: r.get::<_, i32>(7)? != 0,
                })
            })?;
            it.collect::<SqlResult<Vec<_>>>()?
        };

        struct Run {
            run_id: String,
            enc_id: &'static str,
            dungeon: String,
            ids: Vec<i64>,
            start: i64,
            end: i64,
            killed: bool,
        }
        let mut open: HashMap<(i32, i32, &'static str), Run> = HashMap::new();
        let mut runs: Vec<Run> = Vec::new();

        // Pre-seed the open map with existing realm-grouped runs so newly-curated
        // standalone members (e.g. Towering Perfection's Toppled Cubes, added to
        // the encounter after those runs were first grouped) merge into the
        // existing card instead of forming a duplicate run. Keyed identically to
        // the standalone pass, (character, map seed, encounter); the existing run
        // id and its (possibly loot-latched) killed flag are preserved and only
        // extended, never rebuilt.
        {
            struct Existing {
                run_id: String,
                enc_id: &'static str,
                dungeon: String,
                char_id: i32,
                seed: i32,
                start: i64,
                end: i64,
                killed: bool,
            }
            let mut existing: HashMap<String, Existing> = HashMap::new();
            let mut stmt = self.conn.prepare(
                "SELECT f.encounter_run_id, f.boss_object_type, f.dungeon,
                        f.local_char_id, f.map_seed, f.started_at, f.ended_at, r.killed
                 FROM fights f JOIN encounter_runs r ON r.run_id = f.encounter_run_id
                 WHERE f.encounter_run_id IS NOT NULL",
            )?;
            let it = stmt.query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, i32>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, i32>(3)?,
                    r.get::<_, i32>(4)?,
                    r.get::<_, i64>(5)?,
                    r.get::<_, i64>(6)?,
                    r.get::<_, i32>(7)? != 0,
                ))
            })?;
            for row in it {
                let (run_id, otype, dungeon, char_id, seed, started, ended, killed) = row?;
                let Some(enc) = crate::assets::encounter_for_boss_type(otype) else {
                    continue;
                };
                if super::tracker::is_groupable_dungeon(&dungeon)
                    || !crate::assets::encounter_realm_grouped(enc.id)
                {
                    continue;
                }
                let e = existing.entry(run_id.clone()).or_insert(Existing {
                    run_id,
                    enc_id: enc.id,
                    dungeon,
                    char_id: 0,
                    seed: 0,
                    start: started,
                    end: ended,
                    killed,
                });
                if e.char_id == 0 {
                    e.char_id = char_id;
                }
                if e.seed == 0 {
                    e.seed = seed;
                }
                e.start = e.start.min(started);
                e.end = e.end.max(ended);
                e.killed |= killed;
            }
            for (_, e) in existing {
                if e.char_id == 0 || e.seed == 0 {
                    continue;
                }
                let key = (e.char_id, e.seed, e.enc_id);
                // On the rare recycled-seed collision keep the latest-ending run,
                // so freshly-logged standalone members attach to the recent card.
                if open.get(&key).is_some_and(|r| r.end >= e.end) {
                    continue;
                }
                open.insert(
                    key,
                    Run {
                        run_id: e.run_id,
                        enc_id: e.enc_id,
                        dungeon: e.dungeon,
                        ids: Vec::new(),
                        start: e.start,
                        end: e.end,
                        killed: e.killed,
                    },
                );
            }
        }

        for row in rows {
            let Some(enc) = crate::assets::encounter_for_boss_type(row.otype) else {
                continue;
            };
            if super::tracker::is_groupable_dungeon(&row.dungeon)
                || !crate::assets::encounter_realm_grouped(enc.id)
                || row.char_id == 0
                || row.seed == 0
            {
                continue;
            }
            let key = (row.char_id, row.seed, enc.id);
            let start_new = match open.get(&key) {
                Some(r) => row.started - r.end > RUN_GAP_MS,
                None => true,
            };
            if start_new {
                if let Some(prev) = open.remove(&key) {
                    runs.push(prev);
                }
                open.insert(
                    key,
                    Run {
                        run_id: format!(
                            "rr-{}-{}-{:x}-{}",
                            enc.id, row.char_id, row.seed as u32, row.id
                        ),
                        enc_id: enc.id,
                        dungeon: row.dungeon.clone(),
                        ids: vec![row.id],
                        start: row.started,
                        end: row.ended,
                        killed: row.killed,
                    },
                );
            } else {
                let r = open.get_mut(&key).expect("open run exists for key");
                r.ids.push(row.id);
                r.start = r.start.min(row.started);
                r.end = r.end.max(row.ended);
                r.killed = r.killed || row.killed;
            }
        }
        for (_, r) in open.drain() {
            runs.push(r);
        }

        let tx = self.conn.transaction()?;
        for r in &runs {
            // Pre-seeded existing runs that gained no new members need no rewrite.
            if r.ids.is_empty() {
                continue;
            }
            for id in &r.ids {
                tx.execute(
                    "UPDATE fights SET encounter_id = ?1, encounter_run_id = ?2 WHERE id = ?3",
                    params![r.enc_id, r.run_id, id],
                )?;
            }
            tx.execute(
                r#"INSERT INTO encounter_runs (run_id, encounter_id, dungeon, started_at, ended_at, killed)
                   VALUES (?1, 'dungeon_run', ?2, ?3, ?4, ?5)
                   ON CONFLICT(run_id) DO UPDATE SET
                       started_at = MIN(started_at, excluded.started_at),
                       ended_at   = MAX(ended_at, excluded.ended_at),
                       killed     = MAX(killed, excluded.killed)"#,
                params![r.run_id, r.dungeon, r.start, r.end, r.killed as i32],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Fold leftover standalone fights recorded inside a groupable dungeon into
    /// that dungeon instance's card. At write time every
    /// fight in a groupable dungeon shares the instance run id, but older builds
    /// left some rows -- notably treasure crates (Sunken Treasure, Infested
    /// Chest, ...) -- with a NULL run id, so they showed as separate cards.
    ///
    /// Each leftover joins an existing sibling run for the same
    /// (character, dungeon, map seed) instance when one exists within a time-gap
    /// window; otherwise leftovers of one instance form their own run. Only
    /// touches `encounter_run_id IS NULL` rows so it is idempotent.
    #[cfg(test)]
    fn regroup_dungeon_instances(&mut self) -> SqlResult<()> {
        const RUN_GAP_MS: i64 = 30 * 60 * 1000;

        // Existing dungeon-instance runs, so a leftover can join the boss card of
        // its own instance instead of forming a duplicate one.
        struct Existing {
            run_id: String,
            start: i64,
            end: i64,
        }
        let mut existing: HashMap<(i32, String, i32), Vec<Existing>> = HashMap::new();
        {
            let mut stmt = self.conn.prepare(
                "SELECT encounter_run_id, local_char_id, dungeon, map_seed,
                        MIN(started_at), MAX(ended_at)
                 FROM fights WHERE encounter_run_id IS NOT NULL
                 GROUP BY encounter_run_id",
            )?;
            let it = stmt.query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, i32>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, i32>(3)?,
                    r.get::<_, i64>(4)?,
                    r.get::<_, i64>(5)?,
                ))
            })?;
            for row in it {
                let (run_id, char_id, dungeon, seed, start, end) = row?;
                existing
                    .entry((char_id, dungeon, seed))
                    .or_default()
                    .push(Existing { run_id, start, end });
            }
        }

        struct Row {
            id: i64,
            dungeon: String,
            seed: i32,
            char_id: i32,
            started: i64,
            ended: i64,
            killed: bool,
        }
        let rows: Vec<Row> = {
            let mut stmt = self.conn.prepare(
                "SELECT id, dungeon, map_seed, local_char_id, started_at, ended_at, killed
                 FROM fights WHERE encounter_run_id IS NULL ORDER BY started_at, id",
            )?;
            let it = stmt.query_map([], |r| {
                Ok(Row {
                    id: r.get(0)?,
                    dungeon: r.get(1)?,
                    seed: r.get(2)?,
                    char_id: r.get(3)?,
                    started: r.get(4)?,
                    ended: r.get(5)?,
                    killed: r.get::<_, i32>(6)? != 0,
                })
            })?;
            it.collect::<SqlResult<Vec<_>>>()?
        };

        struct Run {
            run_id: String,
            dungeon: String,
            ids: Vec<i64>,
            start: i64,
            end: i64,
            killed: bool,
        }
        // (fight id, run id, dungeon, started, ended, killed) for leftovers that
        // adopt an existing instance run.
        let mut adopt: Vec<(i64, String, String, i64, i64, bool)> = Vec::new();
        let mut open: HashMap<(i32, String, i32), Run> = HashMap::new();
        let mut new_runs: Vec<Run> = Vec::new();

        for row in rows {
            if !super::tracker::is_groupable_dungeon(&row.dungeon)
                || row.char_id == 0
                || row.seed == 0
            {
                continue;
            }
            let key = (row.char_id, row.dungeon.clone(), row.seed);
            if let Some(list) = existing.get(&key) {
                if let Some(e) = list.iter().find(|e| {
                    row.started <= e.end + RUN_GAP_MS && row.ended >= e.start - RUN_GAP_MS
                }) {
                    adopt.push((
                        row.id,
                        e.run_id.clone(),
                        row.dungeon.clone(),
                        row.started,
                        row.ended,
                        row.killed,
                    ));
                    continue;
                }
            }
            let start_new = match open.get(&key) {
                Some(r) => row.started - r.end > RUN_GAP_MS,
                None => true,
            };
            if start_new {
                if let Some(prev) = open.remove(&key) {
                    new_runs.push(prev);
                }
                open.insert(
                    key,
                    Run {
                        run_id: format!("di-{:x}-{}", row.seed as u32, row.id),
                        dungeon: row.dungeon.clone(),
                        ids: vec![row.id],
                        start: row.started,
                        end: row.ended,
                        killed: row.killed,
                    },
                );
            } else {
                let r = open.get_mut(&key).expect("open run exists for key");
                r.ids.push(row.id);
                r.start = r.start.min(row.started);
                r.end = r.end.max(row.ended);
                r.killed |= row.killed;
            }
        }
        for (_, r) in open.drain() {
            new_runs.push(r);
        }

        if adopt.is_empty() && new_runs.is_empty() {
            return Ok(());
        }

        let tx = self.conn.transaction()?;
        for (id, run_id, dungeon, start, end, killed) in &adopt {
            tx.execute(
                "UPDATE fights SET encounter_id = 'dungeon_run', encounter_run_id = ?1 WHERE id = ?2",
                params![run_id, id],
            )?;
            tx.execute(
                r#"INSERT INTO encounter_runs (run_id, encounter_id, dungeon, started_at, ended_at, killed)
                   VALUES (?1, 'dungeon_run', ?2, ?3, ?4, ?5)
                   ON CONFLICT(run_id) DO UPDATE SET
                       started_at = MIN(started_at, excluded.started_at),
                       ended_at   = MAX(ended_at, excluded.ended_at),
                       killed     = MAX(killed, excluded.killed)"#,
                params![run_id, dungeon, start, end, *killed as i32],
            )?;
        }
        for r in &new_runs {
            for id in &r.ids {
                tx.execute(
                    "UPDATE fights SET encounter_id = 'dungeon_run', encounter_run_id = ?1 WHERE id = ?2",
                    params![r.run_id, id],
                )?;
            }
            tx.execute(
                r#"INSERT INTO encounter_runs (run_id, encounter_id, dungeon, started_at, ended_at, killed)
                   VALUES (?1, 'dungeon_run', ?2, ?3, ?4, ?5)
                   ON CONFLICT(run_id) DO UPDATE SET
                       started_at = MIN(started_at, excluded.started_at),
                       ended_at   = MAX(ended_at, excluded.ended_at),
                       killed     = MAX(killed, excluded.killed)"#,
                params![r.run_id, r.dungeon, r.start, r.end, r.killed as i32],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Whether `table` has a column named `column` (used to keep additive
    /// migrations idempotent even if a column already exists).
    fn column_exists(&self, table: &str, column: &str) -> SqlResult<bool> {
        let mut stmt = self
            .conn
            .prepare(&format!("PRAGMA table_info({})", table))?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let name: String = row.get(1)?;
            if name == column {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Populate the `boss_group` column for rows where it is NULL, classifying
    /// each from its persisted dungeon name, boss object type, and boss name.
    /// Idempotent: only untouched (NULL) rows are updated.
    #[cfg(test)]
    fn backfill_boss_groups(&mut self) -> SqlResult<()> {
        let rows: Vec<(i64, String, i32, String)> = {
            let mut stmt = self.conn.prepare(
                "SELECT id, dungeon, boss_object_type, boss_name
                 FROM fights WHERE boss_group IS NULL",
            )?;
            let it = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?;
            it.collect::<SqlResult<Vec<_>>>()?
        };
        if rows.is_empty() {
            return Ok(());
        }
        let tx = self.conn.transaction()?;
        for (id, dungeon, otype, name) in rows {
            let group = crate::assets::boss_group(&dungeon, otype, &name).map(|g| g.as_str());
            tx.execute(
                "UPDATE fights SET boss_group = ?1 WHERE id = ?2",
                params![group, id],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Recompute the `boss_group` for every row from its persisted dungeon/boss
    /// and update rows whose classification changed. Used when the group
    /// taxonomy changes (v7 -> v8: Biome Minibosses split into Heroes of Oryx
    /// tiers). Unlike [`backfill_boss_groups`] this touches non-NULL rows too.
    #[cfg(test)]
    fn reclassify_boss_groups(&mut self) -> SqlResult<()> {
        let rows: Vec<(i64, String, i32, String, Option<String>)> = {
            let mut stmt = self.conn.prepare(
                "SELECT id, dungeon, boss_object_type, boss_name, boss_group FROM fights",
            )?;
            let it = stmt.query_map([], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
            })?;
            it.collect::<SqlResult<Vec<_>>>()?
        };
        if rows.is_empty() {
            return Ok(());
        }
        let tx = self.conn.transaction()?;
        for (id, dungeon, otype, name, current) in rows {
            let group =
                crate::assets::boss_group(&dungeon, otype, &name).map(|g| g.as_str().to_string());
            if group != current {
                tx.execute(
                    "UPDATE fights SET boss_group = ?1 WHERE id = ?2",
                    params![group, id],
                )?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// Delete every stored fight (and its participants) whose boss object type is
    /// in `types`, then drop any encounter run left with no phases. Used to purge
    /// objects that were tracked as fights before being curated out of the boss
    /// set (e.g. Challenge Gate, MV Easy Dropper).
    #[cfg(test)]
    fn purge_fights_by_type(&mut self, types: &[i32]) -> SqlResult<()> {
        if types.is_empty() {
            return Ok(());
        }
        let tx = self.conn.transaction()?;
        for &otype in types {
            tx.execute(
                "DELETE FROM fight_participants WHERE fight_id IN
                 (SELECT id FROM fights WHERE boss_object_type = ?1)",
                params![otype],
            )?;
            tx.execute(
                "DELETE FROM fights WHERE boss_object_type = ?1",
                params![otype],
            )?;
        }
        // Recompute the span of every run that still has phases; a purged phase
        // may have defined the run's earliest start or latest end.
        tx.execute(
            "UPDATE encounter_runs SET
               started_at = (SELECT MIN(started_at) FROM fights
                             WHERE encounter_run_id = encounter_runs.run_id),
               ended_at = (SELECT MAX(ended_at) FROM fights
                           WHERE encounter_run_id = encounter_runs.run_id)
             WHERE run_id IN (SELECT DISTINCT encounter_run_id FROM fights
                              WHERE encounter_run_id IS NOT NULL)",
            [],
        )?;
        tx.execute(
            "DELETE FROM encounter_runs WHERE run_id NOT IN
             (SELECT DISTINCT encounter_run_id FROM fights
              WHERE encounter_run_id IS NOT NULL)",
            [],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Retroactively complete Legacy Lair of Draconis dragon fights whose loot the
    /// paired loot DB attributed to the dragon's self-destruct chest. A legacy
    /// dragon fight is marked `killed = 1` when a chest bag exists in the same map
    /// instance within the fight's loot-link window, since the chest only spawns
    /// once the dragon is defeated.
    ///
    /// Best-effort and idempotent: it only flips still-escaped dragon fights, so it
    /// can run on every open. When the paired loot DB is absent or unreadable it is
    /// a no-op, letting a later paired open repair the history instead.
    #[cfg(test)]
    fn complete_legacy_lod_dragons_from_loot(&mut self, loot_path: Option<&Path>) -> SqlResult<()> {
        let Some(path) = loot_path else {
            return Ok(());
        };
        if !path.exists() {
            return Ok(());
        }
        let loot = match Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_ONLY
                | OpenFlags::SQLITE_OPEN_URI
                | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        ) {
            Ok(c) => c,
            Err(e) => {
                tracing::warn!("[COMBAT] Skipping Legacy LoD completion; loot DB unreadable: {e}");
                return Ok(());
            }
        };
        let _ = loot.busy_timeout(std::time::Duration::from_secs(5));

        let chests: Vec<i32> = crate::assets::lod_dragon_chest_pairs()
            .iter()
            .map(|(_, chest)| *chest)
            .collect();
        let placeholders: Vec<String> = (0..chests.len()).map(|i| format!("?{}", i + 1)).collect();
        let sql = format!(
            "SELECT map_seed, mob_type, timestamp FROM loot_drops
             WHERE map_seed != 0 AND mob_type IN ({})",
            placeholders.join(", ")
        );
        let mut stmt = match loot.prepare(&sql) {
            Ok(s) => s,
            Err(e) => {
                tracing::warn!("[COMBAT] Skipping Legacy LoD completion; loot query failed: {e}");
                return Ok(());
            }
        };
        let drops: Vec<(i32, i32, i64)> =
            match stmt.query_map(rusqlite::params_from_iter(chests.iter()), |r| {
                Ok((
                    r.get::<_, i32>(0)?,
                    r.get::<_, i32>(1)?,
                    r.get::<_, i64>(2)?,
                ))
            }) {
                Ok(rows) => rows.filter_map(Result::ok).collect(),
                Err(e) => {
                    tracing::warn!(
                        "[COMBAT] Skipping Legacy LoD completion; loot read failed: {e}"
                    );
                    return Ok(());
                }
            };
        if drops.is_empty() {
            return Ok(());
        }

        let tx = self.conn.transaction()?;
        for (map_seed, chest_type, ts) in drops {
            let Some(dragon) = crate::assets::boss_for_loot_emitter(chest_type) else {
                continue;
            };
            // The fight window widened by the loot-link tolerances: the chest bag
            // registers at or just after the dragon's self-destruct. Complete only
            // the single closest fight so a reconnect fragment in the same instance
            // cannot turn one chest drop into several kills.
            tx.execute(
                "UPDATE fights SET killed = 1 WHERE id = (
                     SELECT id FROM fights
                     WHERE killed = 0 AND map_seed = ?1 AND boss_object_type = ?2
                       AND started_at <= ?3 AND ended_at >= ?4
                     ORDER BY ABS(ended_at - ?5) LIMIT 1
                 )",
                params![
                    map_seed,
                    dragon,
                    ts + LOOT_LINK_PRE_MS,
                    ts - LOOT_LINK_POST_MS,
                    ts
                ],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Complete every main-boss fight a recorded bag proves was killed.
    ///
    /// Mirrors [`Self::complete_legacy_lod_dragons_from_loot`]: it reads the paired
    /// loot DB (best-effort, a no-op when it is absent or unreadable) for bags that
    /// prove the kill — those holding a boss Mark, those of the bosses whose
    /// guaranteed bag is itself proof (see [`crate::assets::bag_proves_boss_killed`])
    /// and those attributed to a boss at all (see
    /// [`crate::assets::AssetManager::bag_attribution_proves_kill`]) — and latches
    /// the closest still-escaped fight of the bag's attributed boss type in the
    /// same instance. Idempotent, so it runs on every open; the schema-version bump
    /// is what forces one pass over existing history.
    #[cfg(test)]
    fn complete_bosses_from_loot(&mut self, loot_path: Option<&Path>) -> SqlResult<()> {
        let Some(path) = loot_path else {
            return Ok(());
        };
        if !path.exists() {
            return Ok(());
        }
        let marks: Vec<i32> = crate::assets::get_asset_manager()
            .boss_mark_item_ids()
            .into_iter()
            .collect();
        let bag_types = crate::assets::bag_proves_kill_boss_types();
        // Every boss with a still-escaped fight: a bag attributed to one of them
        // proves that boss died (see `AssetManager::bag_attribution_proves_kill`),
        // so those bags are looked up directly rather than by scanning every drop.
        let attributed: Vec<i32> = {
            let mut stmt = self.conn.prepare(
                "SELECT DISTINCT boss_object_type FROM fights
                 WHERE killed = 0 AND boss_object_type > 0",
            )?;
            let rows = stmt.query_map([], |r| r.get::<_, i32>(0))?;
            rows.filter_map(Result::ok)
                .filter(|t| crate::assets::get_asset_manager().bag_attribution_proves_kill(*t))
                .collect()
        };
        if marks.is_empty() && bag_types.is_empty() && attributed.is_empty() {
            return Ok(());
        }
        let loot = match Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_ONLY
                | OpenFlags::SQLITE_OPEN_URI
                | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        ) {
            Ok(c) => c,
            Err(e) => {
                tracing::warn!("[COMBAT] Skipping loot kill proofs; loot DB unreadable: {e}");
                return Ok(());
            }
        };
        let _ = loot.busy_timeout(std::time::Duration::from_secs(5));

        // Either proof selects the drop; the ids are bound in the order the
        // clauses are appended.
        let mut clauses: Vec<String> = Vec::new();
        let mut binds: Vec<i32> = Vec::new();
        if !bag_types.is_empty() {
            let placeholders: Vec<String> =
                (1..=bag_types.len()).map(|i| format!("?{}", i)).collect();
            clauses.push(format!("mob_type IN ({})", placeholders.join(", ")));
            binds.extend_from_slice(bag_types);
        }
        if !marks.is_empty() {
            let placeholders: Vec<String> = (binds.len() + 1..=binds.len() + marks.len())
                .map(|i| format!("?{}", i))
                .collect();
            clauses.push(format!(
                "id IN (SELECT drop_id FROM loot_items WHERE item_id IN ({}))",
                placeholders.join(", ")
            ));
            binds.extend_from_slice(&marks);
        }
        if !attributed.is_empty() {
            let placeholders: Vec<String> = (binds.len() + 1..=binds.len() + attributed.len())
                .map(|i| format!("?{}", i))
                .collect();
            clauses.push(format!("mob_type IN ({})", placeholders.join(", ")));
            binds.extend_from_slice(&attributed);
        }
        let sql = format!(
            "SELECT map_seed, mob_type, timestamp FROM loot_drops
             WHERE map_seed != 0 AND mob_type > 0 AND ({})",
            clauses.join(" OR ")
        );
        let drops: Vec<(i32, i32, i64)> = {
            let mut stmt = match loot.prepare(&sql) {
                Ok(s) => s,
                Err(e) => {
                    tracing::warn!("[COMBAT] Skipping loot kill proofs; loot query failed: {e}");
                    return Ok(());
                }
            };
            let rows = match stmt.query_map(rusqlite::params_from_iter(binds.iter()), |r| {
                Ok((
                    r.get::<_, i32>(0)?,
                    r.get::<_, i32>(1)?,
                    r.get::<_, i64>(2)?,
                ))
            }) {
                Ok(rows) => rows,
                Err(e) => {
                    tracing::warn!("[COMBAT] Skipping loot kill proofs; loot read failed: {e}");
                    return Ok(());
                }
            };
            // Bind the collected rows before the statement drops: `rows` borrows it.
            let collected: Vec<(i32, i32, i64)> = rows.filter_map(Result::ok).collect();
            collected
        };
        if drops.is_empty() {
            return Ok(());
        }

        let tx = self.conn.transaction()?;
        for (map_seed, boss_type, ts) in drops {
            tx.execute(
                "UPDATE fights SET killed = 1 WHERE id = (
                     SELECT id FROM fights
                     WHERE killed = 0 AND map_seed = ?1 AND boss_object_type = ?2
                       AND started_at <= ?3 AND ended_at >= ?4
                     ORDER BY ABS(ended_at - ?5) LIMIT 1
                 )",
                params![
                    map_seed,
                    boss_type,
                    ts + LOOT_LINK_PRE_MS,
                    ts - LOOT_LINK_POST_MS,
                    ts
                ],
            )?;
        }
        tx.commit()?;
        Ok(())
    }
    #[cfg(test)]
    fn backfill_legacy_lod_from_ivory(&mut self) -> SqlResult<()> {
        let ivories: Vec<(i64, i32)> = {
            let mut stmt = self.conn.prepare(
                "SELECT started_at, local_char_id FROM fights
                 WHERE boss_object_type = ?1 ORDER BY started_at",
            )?;
            let rows = stmt
                .query_map(params![crate::assets::LEGACY_LOD_IVORY_BOSS], |r| {
                    Ok((r.get(0)?, r.get(1)?))
                })?
                .collect::<SqlResult<Vec<_>>>()?;
            rows
        };
        for (started_at, char_id) in ivories {
            self.complete_lod_dragons_before_ivory(started_at, char_id)?;
        }
        Ok(())
    }

    /// Mark the Legacy Lair of Draconis run that immediately preceded an Ivory
    /// Wyvern fight fully complete: the Ivory portal only drops once all four
    /// dragons are defeated, so every recorded dragon in that run was killed even
    /// if the local player only observed (and never scored) some of them. Only
    /// still-escaped dragon fights are flipped, so it is safe to call repeatedly.
    fn complete_lod_dragons_before_ivory(
        &mut self,
        ivory_started_at: i64,
        char_id: i32,
    ) -> SqlResult<()> {
        // Pre-v2 rows have no character identity; without it "same character"
        // cannot be established, so inference would leak across players.
        if char_id == 0 {
            return Ok(());
        }
        // A generous cap on the gap between clearing the Lair and entering the
        // Ivory chamber; still tight enough that an Ivory fight is matched to the
        // run it actually followed rather than an earlier session's Lair.
        const FOLLOWUP_WINDOW_MS: i64 = 20 * 60 * 1000;
        // Beyond this gap two same-seed dragon fights are separate instances,
        // matching the generic run-grouping split.
        const RUN_GAP_MS: i64 = 30 * 60 * 1000;
        // Dragon object types are trusted integer constants, so they can be
        // inlined into the IN clause.
        let dragon_list = crate::assets::lod_dragon_chest_pairs()
            .iter()
            .map(|(d, _)| d.to_string())
            .collect::<Vec<_>>()
            .join(", ");
        let earliest = ivory_started_at - FOLLOWUP_WINDOW_MS;

        // Identify the Lair run by its latest dragon fight ending at or just
        // before the Ivory fight for the same character.
        let find_sql = format!(
            "SELECT id, encounter_run_id, map_seed, ended_at FROM fights
             WHERE local_char_id = ?1 AND ended_at <= ?2 AND ended_at >= ?3
               AND boss_object_type IN ({dragon_list})
             ORDER BY ended_at DESC LIMIT 1"
        );
        let found: Option<(i64, Option<String>, i32, i64)> = self
            .conn
            .query_row(
                &find_sql,
                params![char_id, ivory_started_at, earliest],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .optional()?;
        let Some((fight_id, run_id, map_seed, anchor_ended)) = found else {
            return Ok(());
        };

        // Flip every recorded dragon in that run. Prefer the run grouping; fall
        // back to the same map instance (bounded to the anchor's time cluster so a
        // recycled seed cannot flip an unrelated instance), then to the single
        // anchoring fight.
        if let Some(run_id) = run_id {
            self.conn.execute(
                &format!(
                    "UPDATE fights SET killed = 1
                     WHERE killed = 0 AND encounter_run_id = ?1
                       AND boss_object_type IN ({dragon_list})"
                ),
                params![run_id],
            )?;
        } else if map_seed != 0 {
            self.conn.execute(
                &format!(
                    "UPDATE fights SET killed = 1
                     WHERE killed = 0 AND local_char_id = ?1 AND map_seed = ?2
                       AND ended_at BETWEEN ?3 AND ?4
                       AND boss_object_type IN ({dragon_list})"
                ),
                params![
                    char_id,
                    map_seed,
                    anchor_ended - RUN_GAP_MS,
                    anchor_ended + RUN_GAP_MS
                ],
            )?;
        } else {
            self.conn.execute(
                "UPDATE fights SET killed = 1 WHERE killed = 0 AND id = ?1",
                params![fight_id],
            )?;
        }
        Ok(())
    }

    /// Retroactively group fights recorded before generic (non-curated) dungeon
    /// grouping existed. Only fights with trustworthy identity (a non-zero local
    /// character id AND a non-zero map seed) are regrouped, keyed by
    /// (char, dungeon, seed) with a time-gap split so a recycled seed across
    /// sessions cannot merge two unrelated clears. Fights lacking that evidence
    /// keep whatever grouping they already had (curated or standalone) rather
    /// than risk a bad merge. `encounter_runs` is rebuilt from the final fight
    /// assignments so no orphan rows survive.
    #[cfg(test)]
    fn migrate_generic_grouping(&mut self) -> SqlResult<()> {
        const RUN_GAP_MS: i64 = 30 * 60 * 1000;

        struct Row {
            id: i64,
            dungeon: String,
            seed: i32,
            char_id: i32,
            started: i64,
            ended: i64,
            enc_id: Option<String>,
            run_id: Option<String>,
        }
        let rows: Vec<Row> = {
            let mut stmt = self.conn.prepare(
                "SELECT id, dungeon, map_seed, local_char_id, started_at, ended_at,
                        encounter_id, encounter_run_id
                 FROM fights ORDER BY started_at, id",
            )?;
            let it = stmt.query_map([], |r| {
                Ok(Row {
                    id: r.get(0)?,
                    dungeon: r.get(1)?,
                    seed: r.get(2)?,
                    char_id: r.get(3)?,
                    started: r.get(4)?,
                    ended: r.get(5)?,
                    enc_id: r.get(6)?,
                    run_id: r.get(7)?,
                })
            })?;
            it.collect::<SqlResult<Vec<_>>>()?
        };

        // Group trustworthy fights by dungeon instance, splitting on time gaps.
        // A run id from a live session ("{nonce}-{counter}") is authoritative: it
        // marks a real map instance, so two DISTINCT live ids in one tentative
        // group are two separate clears (recycled seed) and must never merge.
        fn is_live_run_id(id: &str) -> bool {
            !id.starts_with("bf-") && !id.starts_with("dg-")
        }
        struct Group {
            synth: String,
            existing: std::collections::BTreeSet<String>,
            members: Vec<(i64, String)>,
            end: i64,
        }
        let mut open: HashMap<(i32, String, i32), Group> = HashMap::new();
        // fight id -> (new run id, new encounter id) for evidence fights.
        let mut assign: HashMap<i64, (String, String)> = HashMap::new();
        let flush = |g: Group, assign: &mut HashMap<i64, (String, String)>| {
            let live: Vec<&String> = g.existing.iter().filter(|s| is_live_run_id(s)).collect();
            // Two distinct live instances collided on (char, seed, time): leave
            // every fight exactly as-is rather than risk merging separate clears.
            if live.len() >= 2 {
                return;
            }
            let run_id = if let Some(live_id) = live.first() {
                (*live_id).clone() // fold others into the authoritative live run
            } else if let Some(min_existing) = g.existing.iter().next() {
                min_existing.clone() // smallest legacy (bf-/dg-) id for stability
            } else {
                g.synth // all members were standalone: deterministic synthetic id
            };
            for (id, enc) in g.members {
                assign.insert(id, (run_id.clone(), enc));
            }
        };
        for row in &rows {
            let groupable = super::tracker::is_groupable_dungeon(&row.dungeon);
            let has_evidence = row.char_id != 0 && row.seed != 0;
            if !(groupable && has_evidence) {
                continue;
            }
            // Keep a curated encounter id (so aux repr types still resolve);
            // otherwise use the "dungeon_run" sentinel.
            let enc = row
                .enc_id
                .clone()
                .filter(|e| e != "dungeon_run")
                .unwrap_or_else(|| "dungeon_run".to_string());
            let key = (row.char_id, row.dungeon.clone(), row.seed);
            let start_new = match open.get(&key) {
                Some(g) => row.started - g.end > RUN_GAP_MS,
                None => true,
            };
            if start_new {
                if let Some(prev) = open.remove(&key) {
                    flush(prev, &mut assign);
                }
                // Synthetic fallback keyed by the first fight id -> globally unique
                // across groups (each fight belongs to exactly one group).
                let synth = format!("dg-{}-{:x}-{}", row.char_id, row.seed as u32, row.id);
                let mut existing = std::collections::BTreeSet::new();
                if let Some(r) = &row.run_id {
                    existing.insert(r.clone());
                }
                open.insert(
                    key,
                    Group {
                        synth,
                        existing,
                        members: vec![(row.id, enc)],
                        end: row.ended,
                    },
                );
            } else {
                let g = open.get_mut(&key).expect("open group exists for key");
                if let Some(r) = &row.run_id {
                    g.existing.insert(r.clone());
                }
                g.members.push((row.id, enc));
                g.end = g.end.max(row.ended);
            }
        }
        for (_, g) in open.drain() {
            flush(g, &mut assign);
        }

        let tx = self.conn.transaction()?;
        for (id, (run_id, enc_id)) in &assign {
            tx.execute(
                "UPDATE fights SET encounter_run_id = ?1, encounter_id = ?2 WHERE id = ?3",
                params![run_id, enc_id, id],
            )?;
        }
        // Rebuild encounter_runs from the final fight assignments (orphan-free).
        tx.execute("DELETE FROM encounter_runs", [])?;
        tx.execute(
            r#"INSERT INTO encounter_runs (run_id, encounter_id, dungeon, started_at, ended_at, killed)
               SELECT encounter_run_id, 'dungeon_run',
                      MIN(dungeon), MIN(started_at), MAX(ended_at), MAX(killed)
               FROM fights
               WHERE encounter_run_id IS NOT NULL
               GROUP BY encounter_run_id"#,
            [],
        )?;
        tx.commit()?;
        Ok(())
    }

    fn create_tables(&self) -> SqlResult<()> {
        self.conn.execute_batch(
            r#"
            CREATE TABLE IF NOT EXISTS fights (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                started_at INTEGER NOT NULL,
                ended_at INTEGER NOT NULL,
                dungeon TEXT NOT NULL,
                dungeon_entered_at INTEGER,
                map_seed INTEGER NOT NULL,
                boss_object_type INTEGER NOT NULL,
                boss_name TEXT NOT NULL,
                boss_max_hp INTEGER NOT NULL,
                boss_start_hp INTEGER NOT NULL,
                local_object_id INTEGER NOT NULL,
                local_char_id INTEGER NOT NULL DEFAULT 0,
                killed INTEGER NOT NULL,
                encounter_id TEXT,
                encounter_run_id TEXT,
                boss_group TEXT,
                local_close_calls INTEGER NOT NULL DEFAULT 0,
                aux_member_count INTEGER,
                reached_zero INTEGER NOT NULL DEFAULT 0,
                joined_late INTEGER NOT NULL DEFAULT 0,
                spirits INTEGER NOT NULL DEFAULT 0,
                leisurely INTEGER NOT NULL DEFAULT 0,
                petless INTEGER NOT NULL DEFAULT 0,
                spectral_hm INTEGER NOT NULL DEFAULT 0,
                shatters_hm INTEGER NOT NULL DEFAULT 0,
                boss_uptime_ms INTEGER NOT NULL DEFAULT 0,
                boosts TEXT,
                abilities TEXT,
                mods TEXT
            );

            CREATE TABLE IF NOT EXISTS stat_awards (
                card_key TEXT PRIMARY KEY,
                char_id INTEGER NOT NULL,
                lone INTEGER NOT NULL DEFAULT 0,
                last INTEGER NOT NULL DEFAULT 0,
                most INTEGER NOT NULL DEFAULT 0
            );

            CREATE TABLE IF NOT EXISTS encounter_runs (
                run_id TEXT PRIMARY KEY,
                encounter_id TEXT NOT NULL,
                dungeon TEXT NOT NULL,
                started_at INTEGER NOT NULL,
                ended_at INTEGER NOT NULL,
                killed INTEGER NOT NULL DEFAULT 0,
                live_origin INTEGER NOT NULL DEFAULT 0
            );

            CREATE TABLE IF NOT EXISTS fight_participants (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                fight_id INTEGER NOT NULL,
                object_id INTEGER NOT NULL,
                object_type INTEGER NOT NULL,
                name TEXT NOT NULL,
                equip0 INTEGER NOT NULL,
                equip1 INTEGER NOT NULL,
                equip2 INTEGER NOT NULL,
                equip3 INTEGER NOT NULL,
                enchants TEXT,
                damage INTEGER NOT NULL,
                hits INTEGER NOT NULL,
                is_local INTEGER NOT NULL,
                provenance TEXT NOT NULL,
                skin_id INTEGER NOT NULL DEFAULT 0,
                tex1 INTEGER NOT NULL DEFAULT 0,
                tex2 INTEGER NOT NULL DEFAULT 0,
                end_status TEXT NOT NULL DEFAULT 'present',
                grave_type INTEGER NOT NULL DEFAULT 0,
                pet_type INTEGER NOT NULL DEFAULT 0,
                pet_abilities TEXT,
                damage_taken INTEGER,
                damage_taken_provenance TEXT,
                guarded_damage INTEGER,
                guarded_hits INTEGER,
                damage_blocked INTEGER,
                damage_taken_hits INTEGER,
                summon_damage INTEGER NOT NULL DEFAULT 0,
                summon_hits INTEGER NOT NULL DEFAULT 0,
                summons TEXT,
                weapons TEXT,
                packet_damage INTEGER NOT NULL DEFAULT 0,
                packet_hits INTEGER NOT NULL DEFAULT 0,
                FOREIGN KEY (fight_id) REFERENCES fights(id) ON DELETE CASCADE
            );

            CREATE TABLE IF NOT EXISTS dungeon_time_totals (
                dungeon TEXT PRIMARY KEY,
                total_time_ms INTEGER NOT NULL DEFAULT 0,
                completions INTEGER NOT NULL DEFAULT 0
            );

            CREATE TABLE IF NOT EXISTS death_broadcasts (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                player TEXT NOT NULL,
                killer TEXT NOT NULL DEFAULT '',
                grave_type INTEGER NOT NULL DEFAULT 0,
                occurred_at INTEGER NOT NULL,
                processed INTEGER NOT NULL DEFAULT 0,
                next_attempt_at INTEGER NOT NULL DEFAULT 0
            );

            CREATE INDEX IF NOT EXISTS idx_fights_started ON fights(started_at);
            CREATE INDEX IF NOT EXISTS idx_fights_ended ON fights(ended_at, started_at);
            CREATE INDEX IF NOT EXISTS idx_fights_loot_link
                ON fights(map_seed, boss_object_type, killed, ended_at, started_at);
            CREATE INDEX IF NOT EXISTS idx_fights_run ON fights(encounter_run_id);
            CREATE INDEX IF NOT EXISTS idx_fights_group ON fights(boss_group);
            CREATE INDEX IF NOT EXISTS idx_participants_fight ON fight_participants(fight_id);
            CREATE INDEX IF NOT EXISTS idx_death_broadcasts_time ON death_broadcasts(occurred_at);
            CREATE INDEX IF NOT EXISTS idx_death_broadcasts_unprocessed
                ON death_broadcasts(processed, occurred_at);
            CREATE INDEX IF NOT EXISTS idx_participants_death_repair
                ON fight_participants(end_status, grave_type, fight_id)
                WHERE end_status = 'nexused' AND grave_type = 0;
            CREATE INDEX IF NOT EXISTS idx_encounter_runs_recent
                ON encounter_runs(ended_at DESC, started_at DESC);
            "#,
        )?;
        Ok(())
    }

    /// Record an observed server PlayerDeath notification (`s.death`) so a death
    /// confirmed after its fight was already stored can still be applied to that
    /// fight, and so the raw signal survives for diagnosing a death that was never
    /// captured. `grave_type` is the notification's `picture_type` (0 when a
    /// legacy text announcement supplied none).
    pub fn insert_death_broadcast(
        &mut self,
        player: &str,
        killer: &str,
        grave_type: i32,
        occurred_at: i64,
    ) -> SqlResult<()> {
        let player = player.trim();
        if player.is_empty() {
            return Ok(());
        }
        self.conn.execute(
            "INSERT INTO death_broadcasts (player, killer, grave_type, occurred_at) \
             VALUES (?1, ?2, ?3, ?4)",
            params![player, killer.trim(), grave_type, occurred_at],
        )?;
        Ok(())
    }

    /// Insert a batch of death broadcasts in a single transaction.
    pub fn insert_death_broadcasts(
        &mut self,
        broadcasts: &[(&str, &str, i32, i64)],
    ) -> SqlResult<usize> {
        if broadcasts.is_empty() {
            return Ok(0);
        }
        let tx = self.conn.savepoint()?;
        let mut inserted = 0usize;
        {
            let mut stmt = tx.prepare(
                "INSERT INTO death_broadcasts (player, killer, grave_type, occurred_at) \
                 VALUES (?1, ?2, ?3, ?4)",
            )?;
            for &(player, killer, grave_type, occurred_at) in broadcasts {
                let player = player.trim();
                if player.is_empty() {
                    continue;
                }
                stmt.execute(params![player, killer.trim(), grave_type, occurred_at])?;
                inserted += 1;
            }
        }
        tx.commit()?;
        Ok(inserted)
    }

    /// Whether any unprocessed death broadcast rows remain in the retry queue.
    pub fn has_unprocessed_death_broadcasts(&self) -> SqlResult<bool> {
        self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM death_broadcasts WHERE processed = 0 LIMIT 1)",
            [],
            |r| r.get(0),
        )
    }

    /// Prune processed death broadcasts older than 30 days (coarse housekeeping).
    pub fn prune_old_death_broadcasts(&mut self) -> SqlResult<usize> {
        const RETENTION_MS: i64 = 30 * 24 * 60 * 60 * 1000;
        const BATCH: i64 = 128;
        let now = chrono::Utc::now().timestamp_millis();
        self.conn.execute(
            "DELETE FROM death_broadcasts WHERE id IN (
                 SELECT id FROM death_broadcasts WHERE processed=1 AND occurred_at<?1
                 ORDER BY occurred_at, id LIMIT ?2)",
            params![now.saturating_sub(RETENTION_MS), BATCH],
        )
    }

    /// Mark stored participants as `died` when a captured death broadcast names
    /// them inside their fight's window.
    ///
    /// The live finalize pass can only use a broadcast that has already arrived.
    /// Concurrent phases are written up to a few hundred ms apart, so a burst of
    /// deaths at the end of a clear can be broadcast after the phase containing
    /// them was stored, which left those deaths recorded as a nexus even though
    /// they were announced. The broadcast is authoritative, so the stored row is
    /// corrected here.
    ///
    /// Only a `nexused` row with no grave is touched -- exactly the rule the live
    /// pass applies (death evidence beats a departure, but never presence). The
    /// broadcast's `grave_type` (the PlayerDeath `picture_type`) is written onto
    /// the row; 0 keeps the UI's generic gravestone. Idempotent: repaired rows no
    /// longer match.
    pub fn repair_remote_deaths(&mut self) -> SqlResult<usize> {
        /// How long a broadcast that matched nothing is retried. A fight is
        /// normally written on the next tick after it ends; this window covers a
        /// late finalize without replaying ancient history forever.
        const CATCHUP_MS: i64 = 15 * 60 * 1000;
        /// How many unprocessed broadcasts one pass may inspect. At startup a
        /// backlog is drained in bounded batches instead of one unbounded scan.
        const BATCH: i64 = 16;
        const RETRY_MS: i64 = 1000;

        let now = chrono::Utc::now().timestamp_millis();
        let broadcasts: Vec<(i64, String, i32, i64)> = {
            let mut stmt = self.conn.prepare(
                "SELECT id, player, grave_type, occurred_at FROM death_broadcasts
                 WHERE processed = 0 AND next_attempt_at<=?1
                 ORDER BY next_attempt_at, occurred_at, id LIMIT ?2",
            )?;
            let rows = stmt.query_map(params![now, BATCH], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
            })?;
            rows.collect::<SqlResult<Vec<_>>>()?
        };
        if broadcasts.is_empty() {
            return Ok(0);
        }

        let tx = self.conn.savepoint()?;
        let mut repaired = 0usize;
        for (id, player, grave_type, occurred_at) in broadcasts {
            let key = super::tracker::sanitize_player_name(&player).to_ascii_lowercase();
            let mut repaired_for_broadcast = 0usize;
            if !key.is_empty() {
                let candidates: Vec<(i64, String)> = {
                    let mut stmt = tx.prepare(REMOTE_DEATH_CANDIDATES_SQL)?;
                    let rows = stmt.query_map(
                        params![
                            occurred_at - super::tracker::DEATH_MATCH_GRACE_MS,
                            occurred_at
                        ],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )?;
                    rows.collect::<SqlResult<Vec<_>>>()?
                };
                for (participant_id, name) in candidates {
                    if super::tracker::sanitize_player_name(&name).to_ascii_lowercase() != key {
                        continue;
                    }
                    repaired_for_broadcast += tx.execute(
                        "UPDATE fight_participants SET end_status = 'died', grave_type = ?2
                         WHERE id = ?1 AND end_status = 'nexused'",
                        params![participant_id, grave_type],
                    )?;
                }
            }
            repaired += repaired_for_broadcast;
            // A successful repair closes the broadcast. A miss is retried for the
            // catch-up window so a fight stored a few ticks later still gets it;
            // after that it is retired so the unprocessed set stays bounded.
            if repaired_for_broadcast > 0
                || key.is_empty()
                || now.saturating_sub(occurred_at) >= CATCHUP_MS
            {
                tx.execute(
                    "UPDATE death_broadcasts SET processed = 1 WHERE id = ?1",
                    params![id],
                )?;
            } else {
                tx.execute(
                    "UPDATE death_broadcasts SET next_attempt_at=?2 WHERE id=?1",
                    params![id, now.saturating_add(RETRY_MS)],
                )?;
            }
        }
        tx.commit()?;
        Ok(repaired)
    }

    /// Add one dungeon run's elapsed time (and, when the boss was killed, one
    /// completion) to the running per-dungeon counter. `dungeon` is the
    /// normalized map name. Independent of the Combat History tracked-boss
    /// toggles: every dungeon run entered contributes its time.
    pub fn add_dungeon_time(
        &mut self,
        dungeon: &str,
        elapsed_ms: i64,
        completed: bool,
    ) -> SqlResult<()> {
        self.conn.execute(
            r#"INSERT INTO dungeon_time_totals (dungeon, total_time_ms, completions)
               VALUES (?1, ?2, ?3)
               ON CONFLICT(dungeon) DO UPDATE SET
                   total_time_ms = total_time_ms + excluded.total_time_ms,
                   completions = completions + excluded.completions"#,
            params![dungeon, elapsed_ms, completed as i64],
        )?;
        Ok(())
    }

    /// A cheap change signature for the per-dungeon time counters: the sum of
    /// all accumulated time. Lets the UI detect newly flushed run time without
    /// re-reading every row each frame.
    pub fn dungeon_time_signature(&self) -> SqlResult<i64> {
        self.conn.query_row(
            "SELECT COALESCE(SUM(total_time_ms), 0) FROM dungeon_time_totals",
            [],
            |row| row.get(0),
        )
    }

    /// Read the running per-dungeon time counters.
    pub fn dungeon_time_totals(&self) -> SqlResult<Vec<DungeonTimeTotal>> {
        let mut stmt = self
            .conn
            .prepare("SELECT dungeon, total_time_ms, completions FROM dungeon_time_totals")?;
        let rows = stmt.query_map([], |row| {
            Ok(DungeonTimeTotal {
                dungeon: row.get(0)?,
                total_time_ms: row.get(1)?,
                completions: row.get(2)?,
            })
        })?;
        rows.collect()
    }

    /// Insert a completed fight and its participants. Returns the new fight id.
    pub fn insert_fight(&mut self, fight: &CompletedFight) -> SqlResult<i64> {
        let boss_group =
            crate::assets::boss_group(&fight.dungeon, fight.boss_object_type, &fight.boss_name)
                .map(|g| g.as_str());
        let tx = self.conn.transaction()?;
        tx.execute(
            r#"INSERT INTO fights
               (started_at, ended_at, dungeon, map_seed, boss_object_type, boss_name,
                boss_max_hp, boss_start_hp, local_object_id, local_char_id, killed,
                encounter_id, encounter_run_id, boss_group, local_close_calls, aux_member_count,
                dungeon_entered_at, reached_zero, joined_late, spirits, leisurely, petless, spectral_hm,
                shatters_hm, boss_uptime_ms, boosts, abilities, mods)
               VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20, ?21, ?22, ?23, ?24, ?25, ?26, ?27, ?28)"#,
            params![
                fight.started_at,
                fight.ended_at,
                fight.dungeon,
                fight.map_seed,
                fight.boss_object_type,
                fight.boss_name,
                fight.boss_max_hp,
                fight.boss_start_hp,
                fight.local_object_id,
                fight.local_char_id,
                fight.killed as i32,
                fight.encounter_id,
                fight.encounter_run_id,
                boss_group,
                fight.local_close_calls,
                fight.aux_member_count,
                fight.dungeon_entered_at,
                fight.reached_zero as i32,
                fight.joined_late as i32,
                fight.spirits,
                fight.leisurely as i32,
                fight.petless as i32,
                fight.spectral_hm as i32,
                fight.shatters_hm as i32,
                fight.boss_uptime_ms,
                serialize_boosts(&fight.boosts),
                serialize_abilities(&fight.abilities),
                serialize_mods(&fight.dungeon_modifiers),
            ],
        )?;
        let fight_id = tx.last_insert_rowid();

        // Maintain the parent encounter-run row (one per grouped run). Its span
        // widens to cover every member phase and `killed` latches once any phase
        // is killed. The parent id is always the "dungeon_run" sentinel so the
        // grouped card is headlined by its dungeon regardless of which phase was
        // inserted first (curated ids live only on the individual fight rows).
        if let (Some(_enc_id), Some(run_id)) = (&fight.encounter_id, &fight.encounter_run_id) {
            tx.execute(
                r#"INSERT INTO encounter_runs (run_id, encounter_id, dungeon, started_at, ended_at, killed, live_origin)
                   VALUES (?1, 'dungeon_run', ?2, ?3, ?4, ?5, 1)
                   ON CONFLICT(run_id) DO UPDATE SET
                       started_at = MIN(started_at, excluded.started_at),
                       ended_at   = MAX(ended_at, excluded.ended_at),
                       killed     = MAX(killed, excluded.killed)"#,
                params![
                    run_id,
                    fight.dungeon,
                    fight.started_at,
                    fight.ended_at,
                    fight.killed as i32,
                ],
            )?;
        }

        for p in &fight.participants {
            tx.execute(
                r#"INSERT INTO fight_participants
                   (fight_id, object_id, object_type, name, equip0, equip1, equip2, equip3,
                    enchants, damage, hits, is_local, provenance, skin_id, tex1, tex2,
                    end_status, grave_type, pet_type, pet_abilities, damage_taken,
                    damage_taken_provenance, guarded_damage, guarded_hits, damage_blocked,
                    damage_taken_hits, summon_damage, summon_hits, summons, weapons,
                    packet_damage, packet_hits)
                   VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20, ?21, ?22, ?23, ?24, ?25, ?26, ?27, ?28, ?29, ?30, ?31, ?32)"#,
                params![
                    fight_id,
                    p.object_id,
                    p.object_type,
                    p.name,
                    p.equipment[0],
                    p.equipment[1],
                    p.equipment[2],
                    p.equipment[3],
                    serialize_enchants(&p.equipment_enchants),
                    p.damage,
                    p.hits as i64,
                    p.is_local as i32,
                    p.provenance.as_str(),
                    p.skin_id,
                    p.tex1 as i32,
                    p.tex2 as i32,
                    p.end_status.as_str(),
                    p.end_status.grave_type(),
                    p.pet.as_ref().map(|pet| pet.pet_type).unwrap_or(0),
                    p.pet.as_ref().map(|pet| serialize_pet_abilities(&pet.abilities)),
                    p.damage_taken,
                    p.damage_taken.map(|_| p.damage_taken_provenance.as_str()),
                    p.guarded_damage,
                    p.guarded_hits.map(|h| h as i64),
                    p.damage_blocked,
                    p.damage_taken_hits.map(|h| h as i64),
                    p.summon_damage,
                    p.summon_hits as i64,
                    serialize_summons(&p.summons),
                    serialize_weapons(&p.weapons),
                    p.packet_damage,
                    p.packet_hits as i64,
                ],
            )?;
        }

        tx.commit()?;
        // The Ivory Wyvern portal only drops once the Lair's four dragons are
        // defeated, so completing this fight retroactively confirms the preceding
        // Lair run was a full clear. These fights are non-Exaltation; if that
        // classification changes, return their selections for award reconciliation.
        if crate::assets::is_legacy_lod_ivory_boss(fight.boss_object_type) {
            self.complete_lod_dragons_before_ivory(fight.started_at, fight.local_char_id)?;
        }
        if self.history_cards_ready().unwrap_or(false) {
            let key = fight
                .encounter_run_id
                .as_deref()
                .map(|run| format!("E{run}"))
                .unwrap_or_else(|| format!("S{fight_id}"));
            let _ = self.rebuild_history_card(&key);
            if crate::assets::is_legacy_lod_ivory_boss(fight.boss_object_type) {
                let _ = self.flush_pending_history_cards(64);
            }
        }
        Ok(fight_id)
    }

    /// Read the most recent fights (headers + participants), newest first.
    pub fn recent_fights(&self, limit: i64) -> SqlResult<Vec<FightRecord>> {
        let mut stmt = self.conn.prepare(
            r#"SELECT id, started_at, ended_at, dungeon, map_seed, boss_object_type,
                      boss_name, boss_max_hp, boss_start_hp, local_object_id, local_char_id, killed,
                      local_close_calls, aux_member_count, dungeon_entered_at, spirits,
                      leisurely, petless, spectral_hm, shatters_hm, boss_uptime_ms,
                      boosts, abilities, mods
               FROM fights ORDER BY started_at DESC LIMIT ?1"#,
        )?;
        let rows = stmt.query_map(params![limit], |row| Self::map_fight_header(row))?;
        let mut fights: Vec<FightRecord> = rows.collect::<SqlResult<_>>()?;
        for fight in &mut fights {
            fight.participants = self.participants_for(fight.id)?;
        }
        Ok(fights)
    }

    fn map_fight_header(row: &rusqlite::Row) -> SqlResult<FightRecord> {
        Ok(FightRecord {
            id: row.get(0)?,
            started_at: row.get(1)?,
            ended_at: row.get(2)?,
            dungeon: row.get(3)?,
            map_seed: row.get(4)?,
            boss_object_type: row.get(5)?,
            boss_name: row.get(6)?,
            boss_max_hp: row.get(7)?,
            boss_start_hp: row.get(8)?,
            local_object_id: row.get(9)?,
            local_char_id: row.get(10)?,
            killed: row.get::<_, i32>(11)? != 0,
            local_close_calls: row.get(12)?,
            aux_member_count: row.get(13)?,
            dungeon_entered_at: row.get(14)?,
            spirits: row.get(15)?,
            leisurely: row.get::<_, i32>(16)? != 0,
            petless: row.get::<_, i32>(17)? != 0,
            spectral_hm: row.get::<_, i32>(18)? != 0,
            shatters_hm: row.get::<_, i32>(19)? != 0,
            boss_uptime_ms: row.get(20)?,
            boosts: parse_boosts(row.get::<_, Option<String>>(21)?.as_deref()),
            abilities: parse_abilities(row.get::<_, Option<String>>(22)?.as_deref()),
            dungeon_modifiers: parse_mods(row.get::<_, Option<String>>(23)?.as_deref()),
            participants: Vec::new(),
        })
    }

    /// Query lightweight fight summaries for the list view, newest first.
    ///
    /// Group-aware: standalone fights appear as themselves, while every phase of
    /// a curated multi-phase encounter is folded into ONE summary keyed by its
    /// run id. Grouping, filtering and the final limit all operate on groups, so
    /// a filter that matches one phase returns the whole encounter and the limit
    /// never slices an encounter in half.
    pub fn list_fights(&self, query: &FightQuery, limit: i64) -> SqlResult<Vec<FightSummary>> {
        if limit <= 0 {
            return Ok(Vec::new());
        }
        if self.history_cards_ready()? {
            return self
                .list_fights_cursor(query, None, limit)
                .map(|(rows, _, _)| rows);
        }
        let variants = self.display_variants()?;
        if query.filter_lone_fighter || query.filter_last_hero || query.filter_most_damage_taken {
            self.register_card_stat_functions(variants.clone())?;
        }
        let mut out = self.standalone_summaries(query, limit, None, &variants)?;
        out.extend(self.encounter_summaries(query, limit, None, &variants)?);
        out.sort_by(|a, b| {
            b.ended_at
                .cmp(&a.ended_at)
                .then(b.started_at.cmp(&a.started_at))
                .then(a.encounter_run_id.cmp(&b.encounter_run_id))
                .then(b.id.cmp(&a.id))
        });
        out.truncate(limit as usize);
        for s in &mut out {
            s.flawless = self.card_is_flawless(s)?;
            let (lone, last, most_dmg) = self.card_secret_stats(s)?;
            s.lone_fighter = lone;
            s.last_hero_standing = last;
            s.most_damage_taken = most_dmg;
        }
        Ok(out)
    }

    /// Whether an Exaltation card earns the "Lone fighter" and/or "Last hero
    /// standing" markers. Both gate on the boss being killed in an Exaltation
    /// (7+ grave-difficulty) dungeon and read only already-stored participant
    /// data, so they apply to legacy cards.
    ///
    /// - **Lone fighter**: the local player finished the card (present at the
    ///   main-boss anchor) and dealt damage, and no other named participant dealt
    ///   any attributed damage across the main boss or any additional tracked
    ///   entity in the card. Unattributed damage is ignored (it is not a
    ///   participant).
    /// - **Last hero standing**: the local player finished at the main-boss
    ///   anchor and every other participant died or nexused, with at least one
    ///   such other participant (a real group existed). Only positive death/nexus
    ///   evidence at the anchor qualifies, so all-`present` legacy rows never flag.
    /// - **Most damage taken**: on the main-boss anchor phase(s), the local
    ///   player took strictly more damage than every other detected teammate,
    ///   with at least one such teammate. Only anchor-phase damage-taken counts:
    ///   the local figure is self-computed and usually exists only for the anchor
    ///   phase, whereas remote players are observed across every auxiliary phase,
    ///   so a card-wide sum would unfairly favour teammates.
    fn card_secret_stats(&self, s: &FightSummary) -> SqlResult<(bool, bool, bool)> {
        if secret_stat_boss(&s.dungeon, s.boss_object_type, &s.boss_name, s.killed).is_none() {
            return Ok((false, false, false));
        }
        // Every fight in the card, flagged as a main-boss (anchor) phase.
        let fights: Vec<(i64, bool)> = match &s.encounter_run_id {
            Some(run) => {
                let mut stmt = self.conn.prepare(
                    "SELECT id, boss_object_type FROM fights WHERE encounter_run_id = ?1",
                )?;
                let rows = stmt.query_map(params![run], |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, i32>(1)? == s.boss_object_type,
                    ))
                })?;
                rows.collect::<SqlResult<Vec<_>>>()?
            }
            None => vec![(s.id, true)],
        };
        if !fights.iter().any(|(_, is_boss)| *is_boss) {
            return Ok((false, false, false));
        }

        let combine = |acc: Option<ParticipantEndStatus>, s: ParticipantEndStatus| {
            Some(match acc {
                Some(prev) => combine_end_status(prev, s),
                None => s,
            })
        };

        let mut local_damage: i64 = 0;
        let mut local_damage_taken: i64 = 0;
        let mut local_seen = false;
        let mut local_anchor: Option<ParticipantEndStatus> = None;
        // object_id -> (total damage, combined anchor status, anchor-phase damage taken)
        let mut others: std::collections::HashMap<i32, (i64, Option<ParticipantEndStatus>, i64)> =
            std::collections::HashMap::new();

        for (fid, is_boss) in &fights {
            let mut stmt = self.conn.prepare(
                "SELECT object_id, is_local, damage, end_status, grave_type, provenance, damage_taken
                 FROM fight_participants WHERE fight_id = ?1",
            )?;
            let rows = stmt.query_map(params![fid], |r| {
                Ok((
                    r.get::<_, i32>(0)?,
                    r.get::<_, i32>(1)? != 0,
                    r.get::<_, i64>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, i32>(4)?,
                    r.get::<_, String>(5)?,
                    r.get::<_, Option<i64>>(6)?.unwrap_or(0),
                ))
            })?;
            for row in rows {
                let (oid, is_local, damage, status_str, grave, prov, damage_taken) = row?;
                let status = ParticipantEndStatus::from_str(&status_str, grave);
                if is_local {
                    local_seen = true;
                    local_damage += damage;
                    // Damage-taken is compared on the main-boss anchor phase(s)
                    // only. The local figure is self-computed and typically exists
                    // solely for the anchor phase, while remote players are
                    // observed across every auxiliary phase, so summing card-wide
                    // would unfairly inflate teammates' totals.
                    if *is_boss {
                        local_damage_taken += damage_taken;
                        local_anchor = combine(local_anchor, status);
                    }
                } else {
                    // Unattributed ("Unknown"/unresolved) damage is not a detected
                    // player and must never disqualify a solo/last-hero card.
                    if DamageProvenance::from_str(&prov) == DamageProvenance::Unresolved {
                        continue;
                    }
                    let e = others.entry(oid).or_insert((0, None, 0));
                    e.0 += damage;
                    if *is_boss {
                        e.1 = combine(e.1, status);
                        e.2 += damage_taken;
                    }
                }
            }
        }

        if !local_seen {
            return Ok((false, false, false));
        }
        let local_present = matches!(local_anchor, Some(ParticipantEndStatus::Present));
        // Lone: local is the sole damage dealer across the whole card (boss phases
        // and any additional tracked entities).
        let lone =
            local_present && local_damage > 0 && others.values().all(|(dmg, _, _)| *dmg <= 0);
        // Last hero: consider only players who reached the boss anchor. Someone who
        // only touched an auxiliary entity and left never "finished the boss", so
        // they neither qualify nor disqualify. All boss-present others must have
        // died or nexused, and at least one such other must exist.
        let boss_others: Vec<&ParticipantEndStatus> = others
            .values()
            .filter_map(|(_, st, _)| st.as_ref())
            .collect();
        let last = local_present
            && !boss_others.is_empty()
            && boss_others.iter().all(|st| {
                matches!(
                    st,
                    ParticipantEndStatus::Died { .. } | ParticipantEndStatus::Nexused
                )
            });
        // Most damage taken: local took strictly more damage than every other
        // detected teammate across the card. Requires a real team (>=1 other) and
        // a positive local figure, so solo cards and data-less legacy rows never
        // flag.
        let most_damage_taken = local_damage_taken > 0
            && !others.is_empty()
            && others.values().all(|(_, _, dt)| local_damage_taken > *dt);
        Ok((lone, last, most_damage_taken))
    }

    /// Reconcile the lifetime award ledger against the current history and return
    /// the authoritative per-character lifetime totals
    /// (`char_id -> (lone, last, most)`). Called after inserts and once at startup
    /// (its first run backfills every historical qualifying card).
    ///
    /// The ledger is a persistent projection of each Exaltation card's current
    /// award flags, keyed by card. Existing cards are re-evaluated on every run so
    /// a late-arriving disqualifier (e.g. an auxiliary entity finalized after the
    /// boss) corrects the record; deleted cards are never revisited, so their last
    /// awarded value survives deletion. Totals are summed from the ledger, making
    /// the returned counts self-healing across crashes and repeated runs.
    pub fn reconcile_stat_awards(
        &mut self,
    ) -> SqlResult<std::collections::HashMap<i32, (i64, i64, i64)>> {
        let query = FightQuery {
            groups: Some(vec![crate::assets::BossGroup::Exaltation
                .as_str()
                .to_string()]),
            ..Default::default()
        };
        let cards = self.list_fights(&query, i64::MAX)?;
        let mut previous_owners = HashSet::new();
        for s in &cards {
            if s.local_char_id == 0 {
                continue;
            }
            let key = Self::stat_award_card_key(s);
            if let Some(previous_owner) = self
                .conn
                .query_row(
                    "SELECT char_id FROM stat_awards WHERE card_key = ?1",
                    params![&key],
                    |row| row.get::<_, i32>(0),
                )
                .optional()?
                .filter(|owner| *owner != 0 && *owner != s.local_char_id)
            {
                previous_owners.insert(previous_owner);
            }
            self.conn.execute(
                "INSERT INTO stat_awards (card_key, char_id, lone, last, most)
                 VALUES (?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT(card_key) DO UPDATE SET char_id = ?2, lone = ?3, last = ?4, most = ?5",
                params![
                    key,
                    s.local_char_id,
                    s.lone_fighter as i64,
                    s.last_hero_standing as i64,
                    s.most_damage_taken as i64
                ],
            )?;
        }
        let mut totals: std::collections::HashMap<i32, (i64, i64, i64)> =
            std::collections::HashMap::new();
        let mut stmt = self.conn.prepare(
            "SELECT char_id, COALESCE(SUM(lone), 0), COALESCE(SUM(last), 0), COALESCE(SUM(most), 0)
             FROM stat_awards GROUP BY char_id",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, i32>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, i64>(3)?,
            ))
        })?;
        for row in rows {
            let (char_id, lone, last, most) = row?;
            totals.insert(char_id, (lone, last, most));
        }
        for previous_owner in previous_owners {
            totals.entry(previous_owner).or_insert((0, 0, 0));
        }
        Ok(totals)
    }

    /// Reconcile only the Exaltation cards changed by a persistence batch.
    ///
    /// Missing or non-Exaltation selections are deliberately ignored so a
    /// deleted card's last lifetime award remains in the ledger.
    pub fn reconcile_stat_awards_for_selections(
        &mut self,
        selections: &[FightSelection],
    ) -> SqlResult<HashMap<i32, (i64, i64, i64)>> {
        if selections.is_empty() {
            return Ok(HashMap::new());
        }
        // Leaves room for group and LIMIT binds below SQLite's default
        // 999-variable ceiling.
        const SELECTION_CHUNK_SIZE: usize = 400;

        let mut fight_ids = HashSet::new();
        let mut run_ids = HashSet::new();
        for selection in selections {
            match selection {
                FightSelection::Single(id) => {
                    fight_ids.insert(*id);
                }
                FightSelection::Encounter(run_id) => {
                    run_ids.insert(run_id.clone());
                }
            }
        }

        let query = FightQuery {
            groups: Some(vec![crate::assets::BossGroup::Exaltation
                .as_str()
                .to_string()]),
            ..Default::default()
        };
        let fight_ids: Vec<i64> = fight_ids.into_iter().collect();
        let run_ids: Vec<String> = run_ids.into_iter().collect();
        // Stat awards do not read `display_object_type`; skip the full-table
        // `display_variants()` scan on every persisted fight.
        let variants = HashMap::new();
        let mut cards = Vec::new();
        for chunk in fight_ids.chunks(SELECTION_CHUNK_SIZE) {
            cards.extend(self.standalone_summaries(&query, i64::MAX, Some(chunk), &variants)?);
        }
        for chunk in run_ids.chunks(SELECTION_CHUNK_SIZE) {
            cards.extend(self.encounter_summaries(&query, i64::MAX, Some(chunk), &variants)?);
        }

        let mut updates = Vec::new();
        for card in &cards {
            if card.local_char_id == 0 {
                continue;
            }
            let key = Self::stat_award_card_key(card);
            let previous_owner = self
                .conn
                .query_row(
                    "SELECT char_id FROM stat_awards WHERE card_key = ?1",
                    params![&key],
                    |row| row.get::<_, i32>(0),
                )
                .optional()?;
            let (lone, last, most) = self.card_secret_stats(card)?;
            updates.push((
                key,
                card.local_char_id,
                previous_owner,
                lone as i64,
                last as i64,
                most as i64,
            ));
        }

        let tx = self.conn.savepoint()?;
        let mut affected_char_ids = HashSet::new();
        for (key, current_owner, previous_owner, lone, last, most) in updates {
            tx.execute(
                "INSERT INTO stat_awards (card_key, char_id, lone, last, most)
                 VALUES (?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT(card_key) DO UPDATE SET char_id = ?2, lone = ?3, last = ?4, most = ?5",
                params![key, current_owner, lone, last, most],
            )?;
            if let Some(char_id) = previous_owner.filter(|id| *id != 0) {
                affected_char_ids.insert(char_id);
            }
            affected_char_ids.insert(current_owner);
        }

        let mut totals = HashMap::new();
        for char_id in affected_char_ids {
            let total = tx.query_row(
                "SELECT COALESCE(SUM(lone), 0), COALESCE(SUM(last), 0),
                        COALESCE(SUM(most), 0)
                 FROM stat_awards WHERE char_id = ?1",
                params![char_id],
                |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, i64>(1)?,
                        row.get::<_, i64>(2)?,
                    ))
                },
            )?;
            totals.insert(char_id, total);
        }
        tx.commit()?;
        Ok(totals)
    }

    fn stat_award_card_key(card: &FightSummary) -> String {
        match &card.encounter_run_id {
            Some(run) => format!("E{run}"),
            None => format!("S{}", card.id),
        }
    }

    /// Sum every character's lifetime close calls from the persisted fight cards
    /// (`local_close_calls` across all fight rows they own). Each low-HP crossing
    /// is attributed to exactly one fight, so summing raw rows never double
    /// counts. Callers apply the result as a monotonic backfill (raising a
    /// character's tally, never lowering it).
    pub fn reconcile_close_calls(&self) -> SqlResult<std::collections::HashMap<i32, i64>> {
        let mut stmt = self.conn.prepare(
            "SELECT local_char_id, COALESCE(SUM(local_close_calls), 0)
             FROM fights WHERE local_char_id != 0 GROUP BY local_char_id",
        )?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, i32>(0)?, r.get::<_, i64>(1)?)))?;
        let mut totals: std::collections::HashMap<i32, i64> = std::collections::HashMap::new();
        for row in rows {
            let (char_id, total) = row?;
            if total > 0 {
                totals.insert(char_id, total);
            }
        }
        Ok(totals)
    }

    /// Sum lifetime close calls for the given characters using the indexed
    /// `fight_close_calls` trigger ledger (avoids scanning `fights`).
    pub fn reconcile_close_calls_for_chars(
        &self,
        char_ids: &HashSet<i32>,
    ) -> SqlResult<HashMap<i32, i64>> {
        self.close_call_ledger_totals(char_ids)
    }

    /// Minimum share of the boss's max HP a participant must deal to count as
    /// having contributed "substantial" damage for the flawless marker.
    const FLAWLESS_MIN_BOSS_DAMAGE_FRACTION: f64 = 0.05;

    /// Whether an Exaltation card earns the "flawless" marker: at
    /// least one participant who finished the fight (never died/nexused) dealt at
    /// least [`FLAWLESS_MIN_BOSS_DAMAGE_FRACTION`] of the boss's HP, took zero
    /// observed damage across every tracked entity in the card and was never hit.
    /// `damage_taken` of `None`/`Some(0)` counts as "took zero" (a positive value
    /// is required to disqualify), since remote players who are never hit record
    /// no value; hits taken disqualify only when the row recorded any, so a card
    /// from before hits-taken tracking keeps the damage-only reading.
    fn card_is_flawless(&self, s: &FightSummary) -> SqlResult<bool> {
        if s.boss_max_hp <= 0 {
            return Ok(false);
        }
        if crate::assets::boss_exempt_from_flawless(s.boss_object_type) {
            return Ok(false);
        }
        if crate::assets::boss_group(&s.dungeon, s.boss_object_type, &s.boss_name)
            != Some(crate::assets::BossGroup::Exaltation)
        {
            return Ok(false);
        }
        // Every fight in the card, flagged as a main-boss (headline type) phase.
        let fights: Vec<(i64, bool)> = match &s.encounter_run_id {
            Some(run) => {
                let mut stmt = self.conn.prepare(
                    "SELECT id, boss_object_type FROM fights WHERE encounter_run_id = ?1",
                )?;
                let rows = stmt.query_map(params![run], |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, i32>(1)? == s.boss_object_type,
                    ))
                })?;
                rows.collect::<SqlResult<Vec<_>>>()?
            }
            None => vec![(s.id, true)],
        };
        let boss_ids: std::collections::HashSet<i64> = fights
            .iter()
            .filter(|(_, b)| *b)
            .map(|(id, _)| *id)
            .collect();
        if boss_ids.is_empty() {
            return Ok(false);
        }
        // Per participant across the whole card: (boss damage, took any positive
        // damage, finished the fight everywhere, was ever hit, hits recorded,
        // damage-taken provenance was partial). A partial provenance means an
        // observed hit could not be valued, so a zero valued-hit count is not
        // evidence the player was never hit.
        let mut acc: std::collections::HashMap<i32, (i64, bool, bool, bool, bool, bool)> =
            std::collections::HashMap::new();
        let mut any_taken_recorded = false;
        for (fid, _) in &fights {
            let is_boss_fight = boss_ids.contains(fid);
            let mut stmt = self.conn.prepare(
                "SELECT object_id, damage, damage_taken, end_status, damage_taken_hits,
                        damage_taken_provenance
                 FROM fight_participants WHERE fight_id = ?1",
            )?;
            let rows = stmt.query_map(params![fid], |r| {
                Ok((
                    r.get::<_, i32>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, Option<i64>>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, Option<i64>>(4)?,
                    r.get::<_, Option<String>>(5)?,
                ))
            })?;
            for row in rows {
                let (oid, damage, taken, status, hits_taken, taken_prov) = row?;
                let e = acc
                    .entry(oid)
                    .or_insert((0, false, true, false, false, false));
                if is_boss_fight {
                    e.0 += damage;
                }
                if taken.is_some() {
                    any_taken_recorded = true;
                }
                if taken.map(|t| t > 0).unwrap_or(false) {
                    e.1 = true;
                }
                if status != "present" {
                    e.2 = false;
                }
                if let Some(hits) = hits_taken {
                    e.4 = true;
                    if hits > 0 {
                        e.3 = true;
                    }
                }
                if taken_prov.as_deref().map(DamageTakenProvenance::from_str)
                    == Some(DamageTakenProvenance::Partial)
                {
                    e.5 = true;
                }
            }
        }
        if !any_taken_recorded {
            return Ok(false);
        }
        let threshold =
            (s.boss_max_hp as f64 * Self::FLAWLESS_MIN_BOSS_DAMAGE_FRACTION).ceil() as i64;
        Ok(acc.values().any(
            |(boss_dmg, took_positive, finished, was_hit, hits_recorded, partial_taken)| {
                *finished
                    && !*took_positive
                    // A recorded hit disqualifies; unknown hits (a card from before
                    // hits-taken tracking) leave the damage-only reading. An
                    // unmatched observed hit is a partial provenance, which
                    // disqualifies even when no value could be resolved.
                    && !(*hits_recorded && *was_hit)
                    && !*partial_taken
                    && *boss_dmg >= threshold
            },
        ))
    }

    /// Summaries for standalone (non-grouped) fights only.
    fn standalone_summaries(
        &self,
        query: &FightQuery,
        limit: i64,
        fight_ids: Option<&[i64]>,
        variants: &HashMap<i32, i32>,
    ) -> SqlResult<Vec<FightSummary>> {
        if fight_ids.is_some_and(|ids| ids.is_empty()) {
            return Ok(Vec::new());
        }
        let mut sql = String::from(
            r#"SELECT f.id, f.started_at, f.ended_at, f.dungeon, f.boss_object_type,
                      f.boss_name, f.boss_max_hp, f.boss_start_hp, f.local_char_id, f.killed,
                      (SELECT COUNT(*) FROM fight_participants p WHERE p.fight_id = f.id),
                      (SELECT p.object_type FROM fight_participants p
                         WHERE p.fight_id = f.id AND p.is_local = 1 LIMIT 1),
                      (SELECT p.skin_id FROM fight_participants p
                         WHERE p.fight_id = f.id AND p.is_local = 1 LIMIT 1),
                      (SELECT p.tex1 FROM fight_participants p
                         WHERE p.fight_id = f.id AND p.is_local = 1 LIMIT 1),
                      (SELECT p.tex2 FROM fight_participants p
                         WHERE p.fight_id = f.id AND p.is_local = 1 LIMIT 1),
                      (SELECT p.end_status FROM fight_participants p
                         WHERE p.fight_id = f.id AND p.is_local = 1 LIMIT 1),
                      f.map_seed, f.local_close_calls, f.leisurely, f.petless, f.spectral_hm,
                      f.shatters_hm
               FROM fights f"#,
        );
        if query.filter_lone_fighter || query.filter_last_hero || query.filter_most_damage_taken {
            // Walk newest-first and stop at the page limit rather than sorting
            // every stat-matching standalone card via the run-id index.
            sql.push_str(" INDEXED BY idx_fights_ended");
        }
        let mut conds: Vec<String> = vec!["f.encounter_run_id IS NULL".to_string()];
        let mut binds: Vec<Box<dyn rusqlite::ToSql>> = Vec::new();
        Self::apply_filters(query, &mut conds, &mut binds);
        self.apply_card_stat_filters(query, false, &mut conds)?;
        if let Some(fight_ids) = fight_ids.filter(|ids| !ids.is_empty()) {
            conds.push(format!(
                "f.id IN ({})",
                std::iter::repeat_n("?", fight_ids.len())
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
            for id in fight_ids {
                binds.push(Box::new(*id));
            }
        }
        sql.push_str(" WHERE ");
        sql.push_str(&conds.join(" AND "));
        sql.push_str(" ORDER BY f.ended_at DESC, f.started_at DESC, f.id DESC LIMIT ?");
        binds.push(Box::new(limit));

        let mut stmt = self.conn.prepare(&sql)?;
        let params = rusqlite::params_from_iter(binds.iter().map(|b| b.as_ref()));
        // One display variant per encounter, so a history stored under both the
        // classic and the reskin id reads with one name and one portrait.
        let rows = stmt.query_map(params, |row| {
            let boss_object_type: i32 = row.get(4)?;
            let stored_name: String = row.get(5)?;
            let display_object_type = display_variant_of(variants, boss_object_type);
            let boss_name = display_boss_name(display_object_type, &stored_name);
            Ok(FightSummary {
                id: row.get(0)?,
                started_at: row.get(1)?,
                ended_at: row.get(2)?,
                dungeon: row.get(3)?,
                map_seed: row.get(16)?,
                boss_object_type,
                display_object_type,
                boss_name: boss_name.clone(),
                boss_max_hp: row.get(6)?,
                boss_start_hp: row.get(7)?,
                local_char_id: row.get(8)?,
                killed: row.get::<_, i32>(9)? != 0,
                participant_count: row.get(10)?,
                local_object_type: row.get(11)?,
                local_skin_id: row.get::<_, Option<i32>>(12)?.unwrap_or(0),
                local_tex1: row.get::<_, Option<i32>>(13)?.unwrap_or(0) as u32,
                local_tex2: row.get::<_, Option<i32>>(14)?.unwrap_or(0) as u32,
                local_died: row.get::<_, Option<String>>(15)?.as_deref() == Some("died"),
                local_close_calls: row.get(17)?,
                encounter_run_id: None,
                encounter_id: None,
                phase_count: 1,
                killed_bosses: vec![(display_object_type, boss_name)],
                flawless: false,
                lone_fighter: false,
                last_hero_standing: false,
                most_damage_taken: false,
                leisurely: row.get::<_, i32>(18)? != 0,
                petless: row.get::<_, i32>(19)? != 0,
                spectral_hm: row.get::<_, i32>(20)? != 0,
                shatters_hm: row.get::<_, i32>(21)? != 0,
            })
        })?;
        rows.collect()
    }

    /// The object type that represents each reskinned encounter for display: the
    /// variant this database recorded most recently, keyed by canonical type.
    ///
    /// Resolved once per list load so every card for one encounter shows a single
    /// name and sprite, whichever variant's id each row was stored under (the
    /// stored ids are never changed). Encounters without a reskin are absent:
    /// their own type is already the display type.
    fn display_variants(&self) -> SqlResult<HashMap<i32, i32>> {
        let groups = crate::assets::encounter_reskin_groups();
        let tracked: Vec<i32> = groups
            .iter()
            .flat_map(|group| group.iter().copied())
            .collect();
        if tracked.is_empty() {
            return Ok(HashMap::new());
        }
        let placeholders = std::iter::repeat_n("?", tracked.len())
            .collect::<Vec<_>>()
            .join(", ");
        let sql = format!(
            "SELECT boss_object_type, MAX(started_at) FROM fights
             WHERE boss_object_type IN ({placeholders}) GROUP BY boss_object_type"
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let latest: HashMap<i32, i64> = stmt
            .query_map(rusqlite::params_from_iter(tracked.iter()), |row| {
                Ok((row.get::<_, i32>(0)?, row.get::<_, i64>(1)?))
            })?
            .collect::<SqlResult<_>>()?;
        let mut out: HashMap<i32, i32> = HashMap::new();
        for group in groups {
            let observed = group
                .iter()
                .filter_map(|t| latest.get(t).map(|recency| (*t, *recency)));
            if let Some(display) = crate::assets::encounter_display_variant(observed) {
                out.insert(crate::assets::encounter_canonical_type(display), display);
            }
        }
        Ok(out)
    }

    /// One summary per encounter run. The headline is the dungeon name; boss
    /// stats/icon and completion come from the run anchor (last real boss); the
    /// participant count is distinct across all phases.
    fn encounter_summaries(
        &self,
        query: &FightQuery,
        limit: i64,
        run_ids: Option<&[String]>,
        variants: &HashMap<i32, i32>,
    ) -> SqlResult<Vec<FightSummary>> {
        if limit <= 0 || run_ids.is_some_and(|ids| ids.is_empty()) {
            return Ok(Vec::new());
        }
        // One display variant per encounter (see `display_variants`), so a run
        // stored under the classic id and one under its seasonal reskin are both
        // titled and pictured by the same variant.
        let mut sql = String::from(
            "SELECT r.run_id, r.encounter_id, r.dungeon, r.started_at, r.ended_at, r.killed
             FROM encounter_runs r",
        );
        let mut conds = Vec::new();
        let mut binds: Vec<Box<dyn rusqlite::ToSql>> = Vec::new();
        Self::apply_encounter_filters(query, &mut conds, &mut binds);
        self.apply_card_stat_filters(query, true, &mut conds)?;
        if let Some(run_ids) = run_ids.filter(|ids| !ids.is_empty()) {
            conds.push(format!(
                "r.run_id IN ({})",
                std::iter::repeat_n("?", run_ids.len())
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
            for run_id in run_ids {
                binds.push(Box::new(run_id.clone()));
            }
        }
        if !conds.is_empty() {
            sql.push_str(" WHERE ");
            sql.push_str(&conds.join(" AND "));
        }
        sql.push_str(" ORDER BY r.ended_at DESC, r.started_at DESC, r.run_id ASC LIMIT ?");
        binds.push(Box::new(limit));

        let mut stmt = self.conn.prepare(&sql)?;
        let params = rusqlite::params_from_iter(binds.iter().map(|b| b.as_ref()));
        let runs: Vec<(String, String, String, i64, i64, i32)> = stmt
            .query_map(params, |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                ))
            })?
            .collect::<SqlResult<_>>()?;

        if runs.is_empty() {
            return Ok(Vec::new());
        }

        let placeholders = std::iter::repeat_n("?", runs.len())
            .collect::<Vec<_>>()
            .join(", ");
        let run_ids: Vec<&str> = runs.iter().map(|(id, ..)| id.as_str()).collect();
        let fight_sql = format!(
            "SELECT encounter_run_id, boss_object_type, boss_max_hp, boss_start_hp,
                    killed, ended_at, boss_name, local_char_id, started_at, map_seed,
                    local_close_calls, spectral_hm, shatters_hm
             FROM fights WHERE encounter_run_id IN ({placeholders})"
        );
        let mut stmt = self.conn.prepare(&fight_sql)?;
        let mut fights_by_run: HashMap<
            String,
            Vec<(
                i32,
                i32,
                i32,
                bool,
                i64,
                String,
                i32,
                i64,
                i32,
                i64,
                bool,
                bool,
            )>,
        > = HashMap::new();
        for row in stmt.query_map(rusqlite::params_from_iter(run_ids.iter()), |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get::<_, i32>(4)? != 0,
                row.get(5)?,
                row.get(6)?,
                row.get(7)?,
                row.get(8)?,
                row.get(9)?,
                row.get(10)?,
                row.get::<_, i32>(11)? != 0,
                row.get::<_, i32>(12)? != 0,
            ))
        })? {
            let (
                run_id,
                otype,
                max_hp,
                start_hp,
                killed,
                ended_at,
                name,
                char_id,
                started_at,
                map_seed,
                close_calls,
                spectral_hm,
                shatters_hm,
            ) = row?;
            fights_by_run.entry(run_id).or_default().push((
                otype,
                max_hp,
                start_hp,
                killed,
                ended_at,
                name,
                char_id,
                started_at,
                map_seed,
                close_calls,
                spectral_hm,
                shatters_hm,
            ));
        }

        let participant_sql = format!(
            "SELECT f.encounter_run_id, COUNT(DISTINCT p.object_id),
                    MAX(CASE WHEN p.is_local = 1 THEN p.object_type END),
                    MAX(CASE WHEN p.is_local = 1 THEN p.skin_id END),
                    MAX(CASE WHEN p.is_local = 1 THEN p.tex1 END),
                    MAX(CASE WHEN p.is_local = 1 THEN p.tex2 END),
                    MAX(CASE WHEN p.is_local = 1 AND p.end_status = 'died' THEN 1 ELSE 0 END)
             FROM fights f LEFT JOIN fight_participants p ON p.fight_id = f.id
             WHERE f.encounter_run_id IN ({placeholders})
             GROUP BY f.encounter_run_id"
        );
        let mut stmt = self.conn.prepare(&participant_sql)?;
        let participant_stats: HashMap<String, LocalStats> = stmt
            .query_map(rusqlite::params_from_iter(run_ids.iter()), |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    LocalStats {
                        participant_count: row.get(1)?,
                        local_object_type: row.get(2)?,
                        local_skin_id: row.get::<_, Option<i32>>(3)?.unwrap_or(0),
                        local_tex1: row.get::<_, Option<i32>>(4)?.unwrap_or(0) as u32,
                        local_tex2: row.get::<_, Option<i32>>(5)?.unwrap_or(0) as u32,
                        local_died: row.get::<_, i32>(6)? != 0,
                    },
                ))
            })?
            .collect::<SqlResult<_>>()?;

        // Leisurely Mode and Challenge Mode's pet stasis are recorded per phase
        // but apply to the whole run (each is activated once, before any boss), so
        // a run is labelled when any of its phases carries it.
        let leisurely_sql = format!(
            "SELECT encounter_run_id, MAX(leisurely), MAX(petless) FROM fights
             WHERE encounter_run_id IN ({placeholders})
             GROUP BY encounter_run_id"
        );
        let mut stmt = self.conn.prepare(&leisurely_sql)?;
        let leisurely_runs: HashMap<String, (bool, bool)> = stmt
            .query_map(rusqlite::params_from_iter(run_ids.iter()), |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    (row.get::<_, i32>(1)? != 0, row.get::<_, i32>(2)? != 0),
                ))
            })?
            .collect::<SqlResult<_>>()?;

        let mut out = Vec::new();
        for (run_id, encounter_id, dungeon, started_at, ended_at, stored_killed) in runs {
            let (leisurely, petless) = leisurely_runs.get(&run_id).copied().unwrap_or_default();
            let phases = fights_by_run.remove(&run_id).unwrap_or_default();
            let shatters_hm = shatters_run_is_hard_mode(phases.iter().map(|p| (p.0, p.11)));
            // Spectral Penitentiary is hard mode only when Murcian's own row is.
            let spectral_hm = phases
                .iter()
                .any(|p| crate::assets::is_spectral_murcian(p.0) && p.10);
            let phase_stats: Vec<PhaseStat> =
                phases.iter().map(|p| (p.0, p.1, p.2, p.3, p.4)).collect();
            // Moonlight Village headlines on the dancer the dance ended on (see
            // `mv_dancer_main`); its row is picked the same way as every other
            // anchor so the HP bar and completion state come from that phase.
            let (mut boss_object_type, boss_max_hp, boss_start_hp, killed) = encounter_card_anchor(
                &phase_stats,
                mv_dancer_main(phases.iter().map(|p| (p.0, p.7))),
                stored_killed != 0,
            );
            // The card's phase count must match the collapsed detail view:
            // duplicate same-(type,name) phases of a dedup-prone boss (a
            // re-detected Sage Genji on a summoner run, a re-spawned Prismimic)
            // fold to one. Every other phase -- including genuinely multi-instance
            // bosses like Pentaract towers -- counts individually.
            let phase_count = {
                use std::collections::HashSet;
                let mut seen: HashSet<(i32, String)> = HashSet::new();
                let mut count = 0i64;
                for p in &phases {
                    if crate::assets::is_dedup_prone_boss(p.0) {
                        if seen.insert((p.0, p.5.clone())) {
                            count += 1;
                        }
                    } else {
                        count += 1;
                    }
                }
                count
            };
            // Realm-grouped encounters are titled by the encounter name (not the
            // "Realm" map name); a multi-boss dungeon run is headlined by its
            // dungeon; a lone boss keeps its own name.
            let object_types: Vec<i32> = phases.iter().map(|p| p.0).collect();
            let display_name = encounter_card_name(
                &dungeon,
                boss_object_type,
                &phases
                    .iter()
                    .map(|p| (p.0, p.4, p.5.as_str()))
                    .collect::<Vec<_>>(),
                &variants,
            );
            let local_char_id = phases
                .iter()
                .find_map(|phase| (phase.6 != 0).then_some(phase.6))
                .unwrap_or(0);
            let local = participant_stats.get(&run_id).cloned().unwrap_or_default();
            let run_close_calls: i64 = phases.iter().map(|p| p.9 as i64).sum();

            // Boss line: the distinct real (non-aux) bosses that were killed, in
            // the order the player faced them. Ordering by start time keeps the
            // facing order stable even when bosses die within moments of each
            // other, where kill (ended_at) order would scramble them.
            let mut killed_bosses: Vec<(i32, String)> = Vec::new();
            let mut ordered = phases.clone();
            ordered.sort_by_key(|phase| (phase.7, phase.4));
            for phase in &ordered {
                let is_real = crate::assets::aux_target_for_type(phase.0).is_none();
                let display_type = display_variant_of(&variants, phase.0);
                if is_real && phase.3 && !killed_bosses.iter().any(|(t, _)| *t == display_type) {
                    killed_bosses.push((
                        display_type,
                        strip_boss_phase_suffix(&display_boss_name(display_type, &phase.5))
                            .to_string(),
                    ));
                }
            }
            if killed_bosses.is_empty() {
                for phase in &ordered {
                    let is_real = crate::assets::aux_target_for_type(phase.0).is_none();
                    let display_type = display_variant_of(&variants, phase.0);
                    if is_real && !killed_bosses.iter().any(|(t, _)| *t == display_type) {
                        killed_bosses.push((
                            display_type,
                            strip_boss_phase_suffix(&display_boss_name(display_type, &phase.5))
                                .to_string(),
                        ));
                    }
                }
            }
            if killed_bosses.is_empty() {
                killed_bosses.push((
                    boss_object_type,
                    realm_headline(&dungeon, &object_types)
                        .map(|n| n.to_string())
                        .unwrap_or_else(|| dungeon.clone()),
                ));
            }
            // Some encounters (e.g. Cultist Hideout) spawn several alternative
            // cult-leader bosses that funnel into one headline boss; only the
            // headline name is meaningful on the card. The parent encounter_runs
            // row stores a "dungeon_run" sentinel, so resolve the real encounter
            // from the member boss types instead.
            let real_enc = ordered
                .iter()
                .find_map(|phase| crate::assets::encounter_for_boss_type(phase.0));
            if let Some(enc) = real_enc {
                if crate::assets::encounter_headline_only(enc.id) {
                    killed_bosses = vec![(
                        display_variant_of(&variants, enc.anchor_type),
                        enc.display_name.to_string(),
                    )];
                    // The card's picture is always the headline boss's, even when
                    // only escaping segments took damage and the anchor phase was
                    // never recorded (e.g. Towering Perfection's core).
                    boss_object_type = enc.anchor_type;
                }
            }

            out.push(FightSummary {
                id: 0,
                started_at,
                ended_at,
                dungeon,
                map_seed: phases.first().map(|p| p.8).unwrap_or(0),
                boss_object_type,
                display_object_type: display_variant_of(&variants, boss_object_type),
                boss_name: display_name,
                boss_max_hp,
                boss_start_hp,
                local_char_id,
                killed,
                participant_count: local.participant_count,
                local_object_type: local.local_object_type,
                local_skin_id: local.local_skin_id,
                local_tex1: local.local_tex1,
                local_tex2: local.local_tex2,
                local_died: local.local_died,
                local_close_calls: run_close_calls,
                encounter_run_id: Some(run_id),
                encounter_id: Some(encounter_id),
                phase_count,
                killed_bosses,
                flawless: false,
                lone_fighter: false,
                last_hero_standing: false,
                most_damage_taken: false,
                leisurely,
                petless,
                spectral_hm,
                shatters_hm,
            });
        }
        Ok(out)
    }

    /// Query full fight records (with participants) matching a filter.
    pub fn search_fights(&self, query: &FightQuery, limit: i64) -> SqlResult<Vec<FightRecord>> {
        let mut sql = String::from(
            r#"SELECT id, started_at, ended_at, dungeon, map_seed, boss_object_type,
                      boss_name, boss_max_hp, boss_start_hp, local_object_id, local_char_id, killed,
                      local_close_calls, aux_member_count, dungeon_entered_at, spirits,
                      leisurely, petless, spectral_hm, shatters_hm, boss_uptime_ms,
                      boosts, abilities, mods
               FROM fights"#,
        );
        let mut conds: Vec<String> = Vec::new();
        let mut binds: Vec<Box<dyn rusqlite::ToSql>> = Vec::new();
        Self::apply_filters_unqualified(query, &mut conds, &mut binds);
        if !conds.is_empty() {
            sql.push_str(" WHERE ");
            sql.push_str(&conds.join(" AND "));
        }
        sql.push_str(" ORDER BY started_at DESC LIMIT ?");
        binds.push(Box::new(limit));

        let mut stmt = self.conn.prepare(&sql)?;
        let params = rusqlite::params_from_iter(binds.iter().map(|b| b.as_ref()));
        let rows = stmt.query_map(params, |row| Self::map_fight_header(row))?;
        let mut fights: Vec<FightRecord> = rows.collect::<SqlResult<_>>()?;
        for fight in &mut fights {
            fight.participants = self.participants_for(fight.id)?;
        }
        Ok(fights)
    }

    /// Load a single fight (header + participants) by id.
    pub fn fight_detail(&self, fight_id: i64) -> SqlResult<Option<FightRecord>> {
        let mut stmt = self.conn.prepare(
            r#"SELECT id, started_at, ended_at, dungeon, map_seed, boss_object_type,
                      boss_name, boss_max_hp, boss_start_hp, local_object_id, local_char_id, killed,
                      local_close_calls, aux_member_count, dungeon_entered_at, spirits,
                      leisurely, petless, spectral_hm, shatters_hm, boss_uptime_ms,
                      boosts, abilities, mods
               FROM fights WHERE id = ?1"#,
        )?;
        let mut rows = stmt.query_map(params![fight_id], |row| Self::map_fight_header(row))?;
        let Some(first) = rows.next() else {
            return Ok(None);
        };
        let mut fight = first?;
        fight.boss_name = display_boss_name(fight.boss_object_type, &fight.boss_name);
        fight.participants = self.participants_for(fight.id)?;
        Ok(Some(fight))
    }

    /// Load a grouped encounter (ordered phases + aggregated roster) by run id.
    pub fn encounter_detail(&self, run_id: &str) -> SqlResult<Option<EncounterRecord>> {
        let run = self.conn.query_row(
            "SELECT encounter_id, dungeon, started_at, ended_at, killed
             FROM encounter_runs WHERE run_id = ?1",
            params![run_id],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, i64>(3)?,
                    row.get::<_, i32>(4)? != 0,
                ))
            },
        );
        let (encounter_id, dungeon, started_at, ended_at, stored_killed) = match run {
            Ok(r) => r,
            Err(rusqlite::Error::QueryReturnedNoRows) => return Ok(None),
            Err(e) => return Err(e),
        };
        // Ordered phases with hydrated participants (batched in one query).
        let mut stmt = self.conn.prepare(
            r#"SELECT id, started_at, ended_at, dungeon, map_seed, boss_object_type,
                      boss_name, boss_max_hp, boss_start_hp, local_object_id, local_char_id, killed,
                      local_close_calls, aux_member_count, dungeon_entered_at, spirits,
                      leisurely, petless, spectral_hm, shatters_hm, boss_uptime_ms,
                      boosts, abilities, mods
               FROM fights WHERE encounter_run_id = ?1 ORDER BY started_at ASC, id ASC"#,
        )?;
        let mut phases: Vec<FightRecord> = stmt
            .query_map(params![run_id], |row| Self::map_fight_header(row))?
            .collect::<SqlResult<_>>()?;
        let phase_stats: Vec<PhaseStat> = phases
            .iter()
            .map(|p| {
                (
                    p.boss_object_type,
                    p.boss_max_hp,
                    p.boss_start_hp,
                    p.killed,
                    p.ended_at,
                )
            })
            .collect();
        let anchor = if let Some(dancer) =
            mv_dancer_main(phases.iter().map(|p| (p.boss_object_type, p.started_at)))
        {
            phases
                .iter()
                .filter(|p| p.boss_object_type == dancer)
                .max_by_key(|p| p.ended_at)
                .map(|p| {
                    let enc_id = phases
                        .iter()
                        .find_map(|ph| crate::assets::encounter_for_boss_type(ph.boss_object_type))
                        .map(|e| e.id);
                    (
                        p.boss_object_type,
                        p.boss_max_hp,
                        p.boss_start_hp,
                        run_killed(enc_id, &phase_stats, p.killed),
                    )
                })
        } else {
            pick_anchor(&phase_stats)
        };
        let anchor_killed = anchor.map(|a| a.3).unwrap_or(false);
        let anchor_object_type = anchor.map(|a| a.0).unwrap_or(0);
        if !phases.is_empty() {
            let phase_ids: Vec<i64> = phases.iter().map(|p| p.id).collect();
            let mut by_fight = self.participants_for_batch(&phase_ids)?;
            for phase in &mut phases {
                phase.participants = by_fight.remove(&phase.id).unwrap_or_default();
            }
        }

        let object_types: Vec<i32> = phases.iter().map(|p| p.boss_object_type).collect();
        // A run-level `killed` completes the card only for loot-completable
        // encounters (Towering Perfection), where the core can drop its bag
        // without ever being seen dying; other cards keep pure anchor completion.
        let loot_completable = object_types
            .iter()
            .find_map(|&t| crate::assets::encounter_for_boss_type(t))
            .is_some_and(|e| crate::assets::encounter_supports_loot_completion(e.id));
        let killed = anchor_killed
            || (loot_completable && stored_killed)
            // Moonlight Village is cleared by its three dancers; the anchor can
            // land on an escaped Kitsune Umi fought afterwards.
            || mv_dancers_cleared(phases.iter().map(|p| (p.boss_object_type, p.killed)));
        let display_name = if let Some(headline) = realm_headline(&dungeon, &object_types) {
            // Title by the anchor boss's current (seasonal) name.
            display_boss_name(anchor_object_type, headline)
        } else if phases.len() > 1 {
            dungeon.clone()
        } else {
            phases
                .first()
                .map(|p| display_boss_name(p.boss_object_type, &p.boss_name))
                .unwrap_or_else(|| dungeon.clone())
        };
        let roster = aggregate_roster(&phases);
        let anchor_statuses = anchor_end_statuses(&phases, anchor_object_type);
        let mut phases = collapse_duplicate_boss_phases(&collapse_aux_phases(&phases));
        for phase in &mut phases {
            phase.boss_name = display_boss_name(phase.boss_object_type, &phase.boss_name);
        }
        unify_phase_end_statuses(&mut phases, &anchor_statuses);
        // A death seen on a concurrent add-on phase (e.g. dying to a Nest boss's
        // invulnerable-phase adds) is inherited by the main boss and every other
        // phase, so it isn't hidden as a spurious Nexused on the boss card.
        propagate_aux_deaths(&mut phases);

        Ok(Some(EncounterRecord {
            run_id: run_id.to_string(),
            encounter_id,
            display_name,
            dungeon,
            started_at,
            ended_at,
            killed,
            leisurely: phases.iter().any(|p| p.leisurely),
            petless: phases.iter().any(|p| p.petless),
            spectral_hm: phases
                .iter()
                .any(|p| crate::assets::is_spectral_murcian(p.boss_object_type) && p.spectral_hm),
            shatters_hm: shatters_run_is_hard_mode(
                phases.iter().map(|p| (p.boss_object_type, p.shatters_hm)),
            ),
            anchor_object_type,
            phases,
            roster,
        }))
    }

    /// Delete either a single fight or a whole encounter run, transactionally.
    pub fn delete_selection(&mut self, selection: &FightSelection) -> SqlResult<()> {
        match selection {
            FightSelection::Single(id) => self.delete_fight(*id),
            FightSelection::Encounter(run_id) => {
                let tx = self.conn.transaction()?;
                tx.execute(
                    "DELETE FROM fight_participants WHERE fight_id IN
                     (SELECT id FROM fights WHERE encounter_run_id = ?1)",
                    params![run_id],
                )?;
                tx.execute(
                    "DELETE FROM fights WHERE encounter_run_id = ?1",
                    params![run_id],
                )?;
                tx.execute(
                    "DELETE FROM encounter_runs WHERE run_id = ?1",
                    params![run_id],
                )?;
                tx.execute(
                    "DELETE FROM history_cards WHERE card_key = ?1",
                    params![format!("E{run_id}")],
                )?;
                tx.execute(
                    "DELETE FROM pending_history_cards WHERE card_key = ?1",
                    params![format!("E{run_id}")],
                )?;
                tx.commit()
            }
        }
    }

    /// Delete many selections (single fights and/or encounter runs) in one
    /// transaction. Returns the number of selections processed.
    pub fn delete_selections(&mut self, selections: &[FightSelection]) -> SqlResult<usize> {
        if selections.is_empty() {
            return Ok(0);
        }
        let tx = self.conn.transaction()?;
        for selection in selections {
            match selection {
                FightSelection::Single(id) => {
                    tx.execute(
                        "DELETE FROM fight_participants WHERE fight_id = ?1",
                        params![id],
                    )?;
                    tx.execute("DELETE FROM fights WHERE id = ?1", params![id])?;
                    tx.execute(
                        "DELETE FROM history_cards WHERE card_key = ?1",
                        params![format!("S{id}")],
                    )?;
                    tx.execute(
                        "DELETE FROM pending_history_cards WHERE card_key = ?1",
                        params![format!("S{id}")],
                    )?;
                }
                FightSelection::Encounter(run_id) => {
                    tx.execute(
                        "DELETE FROM fight_participants WHERE fight_id IN
                         (SELECT id FROM fights WHERE encounter_run_id = ?1)",
                        params![run_id],
                    )?;
                    tx.execute(
                        "DELETE FROM fights WHERE encounter_run_id = ?1",
                        params![run_id],
                    )?;
                    tx.execute(
                        "DELETE FROM encounter_runs WHERE run_id = ?1",
                        params![run_id],
                    )?;
                    tx.execute(
                        "DELETE FROM history_cards WHERE card_key = ?1",
                        params![format!("E{run_id}")],
                    )?;
                    tx.execute(
                        "DELETE FROM pending_history_cards WHERE card_key = ?1",
                        params![format!("E{run_id}")],
                    )?;
                }
            }
        }
        tx.commit()?;
        Ok(selections.len())
    }

    /// Every selection identity matching a query (grouped rows as one
    /// `Encounter` selection, standalone fights as `Single`). Used by the
    /// "delete filtered" action to remove all matches, not just the visible page.
    pub fn selections_matching(&self, query: &FightQuery) -> SqlResult<Vec<FightSelection>> {
        if self.history_cards_ready()? {
            return self.selections_matching_cards(query);
        }
        if query.filter_lone_fighter || query.filter_last_hero || query.filter_most_damage_taken {
            self.register_card_stat_functions(self.display_variants()?)?;
        }
        let mut sql = String::from("SELECT f.id, f.started_at, f.ended_at FROM fights f");
        let mut conds = vec!["f.encounter_run_id IS NULL".to_string()];
        let mut binds: Vec<Box<dyn rusqlite::ToSql>> = Vec::new();
        Self::apply_filters(query, &mut conds, &mut binds);
        self.apply_card_stat_filters(query, false, &mut conds)?;
        sql.push_str(" WHERE ");
        sql.push_str(&conds.join(" AND "));

        let mut stmt = self.conn.prepare(&sql)?;
        let params = rusqlite::params_from_iter(binds.iter().map(|b| b.as_ref()));
        let mut selections: Vec<(FightSelection, i64, i64)> = stmt
            .query_map(params, |row| {
                Ok((
                    FightSelection::Single(row.get(0)?),
                    row.get(1)?,
                    row.get(2)?,
                ))
            })?
            .collect::<SqlResult<_>>()?;

        let mut sql =
            String::from("SELECT r.run_id, r.started_at, r.ended_at FROM encounter_runs r");
        let mut conds = Vec::new();
        let mut binds: Vec<Box<dyn rusqlite::ToSql>> = Vec::new();
        Self::apply_encounter_filters(query, &mut conds, &mut binds);
        self.apply_card_stat_filters(query, true, &mut conds)?;
        if !conds.is_empty() {
            sql.push_str(" WHERE ");
            sql.push_str(&conds.join(" AND "));
        }

        let mut stmt = self.conn.prepare(&sql)?;
        let params = rusqlite::params_from_iter(binds.iter().map(|b| b.as_ref()));
        selections.extend(
            stmt.query_map(params, |row| {
                Ok((
                    FightSelection::Encounter(row.get(0)?),
                    row.get(1)?,
                    row.get(2)?,
                ))
            })?
            .collect::<SqlResult<Vec<_>>>()?,
        );
        selections.sort_by(|a, b| {
            b.2.cmp(&a.2)
                .then(b.1.cmp(&a.1))
                .then_with(|| match (&a.0, &b.0) {
                    (FightSelection::Single(a), FightSelection::Single(b)) => b.cmp(a),
                    (FightSelection::Encounter(a), FightSelection::Encounter(b)) => a.cmp(b),
                    (FightSelection::Single(_), FightSelection::Encounter(_)) => {
                        std::cmp::Ordering::Less
                    }
                    (FightSelection::Encounter(_), FightSelection::Single(_)) => {
                        std::cmp::Ordering::Greater
                    }
                })
        });
        Ok(selections
            .into_iter()
            .map(|(selection, _, _)| selection)
            .collect())
    }

    /// Every selection identity matching a query, up to `limit`.
    ///
    /// This compatibility API retains the list query's bounded retrieval.
    pub fn all_selections(&self, query: &FightQuery, limit: i64) -> SqlResult<Vec<FightSelection>> {
        Ok(self
            .list_fights(query, limit)?
            .into_iter()
            .map(|summary| summary.selection())
            .collect())
    }

    /// Find the killed fight card a loot drop belongs to, matched by map
    /// instance (`map_seed`), boss/mob type, and drop time falling inside the
    /// fight window widened by the link tolerances. Returns the card selection
    /// (grouped run or single fight) nearest in time, or `None` when nothing
    /// matches. A drop with `map_seed == 0` or a non-boss source never matches,
    /// since the instance is unknown. Dungeon name is intentionally NOT part of
    /// the key: the loot and combat subsystems can store it differently (e.g. a
    /// raw `{s.wine_cellar}` token vs the resolved `Wine Cellar`), and the
    /// random per-instance seed already disambiguates the map.
    pub fn find_killed_fight(
        &self,
        map_seed: i32,
        mob_type: i32,
        timestamp: i64,
    ) -> SqlResult<Option<FightSelection>> {
        if map_seed == 0 || mob_type <= 0 {
            return Ok(None);
        }
        // A self-destructing boss's loot is emitted by a proxy chest (Legacy Lair
        // of Draconis dragons). Resolve the chest's drops back to the boss fight.
        let mob_type = crate::assets::boss_for_loot_emitter(mob_type).unwrap_or(mob_type);
        // A seasonal reskin is a separate object type, but its anonymously emitted
        // loot is attributed to the canonical boss (e.g. Janus the Doorwarden
        // 8200 vs its Season 31 "Infested" reskin 46385), so match the whole
        // reskin family, not just the exact type.
        let mut types: Vec<i32> = vec![mob_type];
        types.extend(crate::assets::boss_loot_family(mob_type));
        types.sort_unstable();
        types.dedup();

        let lo = timestamp - LOOT_LINK_POST_MS;
        let hi = timestamp + LOOT_LINK_PRE_MS;
        // Nearest killing fight across the family; ties broken by the older id.
        let mut best: Option<(i64, i64, Option<String>)> = None;
        for candidate in types {
            let mut stmt = self.conn.prepare(
                "SELECT id, encounter_run_id, ended_at FROM fights
                 WHERE killed = 1 AND map_seed = ?1 AND boss_object_type = ?2
                   AND ended_at >= ?3 AND started_at <= ?4
                 ORDER BY ABS(ended_at - ?5) ASC, id ASC LIMIT 1",
            )?;
            let mut rows =
                stmt.query_map(params![map_seed, candidate, lo, hi, timestamp], |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, Option<String>>(1)?,
                        row.get::<_, i64>(2)?,
                    ))
                })?;
            let Some(row) = rows.next() else { continue };
            let (id, run, ended) = row?;
            let distance = (ended - timestamp).abs();
            if best.as_ref().map_or(true, |(d, _, _)| distance < *d) {
                best = Some((distance, id, run));
            }
        }

        Ok(best.map(|(_, id, run)| match run {
            Some(run) => FightSelection::Encounter(run),
            None => FightSelection::Single(id),
        }))
    }

    /// Latch `killed = 1` on the encounter run(s) of a loot-completed realm
    /// event for a given map instance, keyed by the member fights' `encounter_id`
    /// and `map_seed`. Used when a bag from the event's core boss proves the
    /// event finished even though the core was never observed dying (see
    /// [`crate::assets::encounter_loot_completes`]). No-op when no matching run
    /// exists yet. The random per-instance `map_seed` scopes it to one realm.
    ///
    /// Returns the selections of the runs it completed, so the caller can
    /// reconcile their awards and invalidate an open Combat History view (a
    /// completion adds no fight, so a fight-count poll cannot see it).
    pub fn mark_encounter_killed_by_loot(
        &mut self,
        map_seed: i32,
        encounter_id: &str,
    ) -> SqlResult<Vec<FightSelection>> {
        if map_seed == 0 {
            return Ok(Vec::new());
        }
        let tx = self.conn.transaction()?;
        // Collect the runs first: the update below only reports the row count.
        let run_ids: Vec<String> = {
            let mut stmt = tx.prepare(
                "SELECT DISTINCT encounter_run_id FROM fights
                 WHERE encounter_id = ?1 AND map_seed = ?2
                   AND encounter_run_id IS NOT NULL
                   AND encounter_run_id IN (SELECT run_id FROM encounter_runs WHERE killed = 0)",
            )?;
            let rows = stmt.query_map(params![encounter_id, map_seed], |row| {
                row.get::<_, String>(0)
            })?;
            rows.collect::<SqlResult<Vec<String>>>()?
        };
        if run_ids.is_empty() {
            tx.commit()?;
            return Ok(Vec::new());
        }
        tx.execute(
            "UPDATE encounter_runs SET killed = 1
             WHERE killed = 0 AND run_id IN (
                 SELECT DISTINCT encounter_run_id FROM fights
                 WHERE encounter_id = ?1 AND map_seed = ?2
                   AND encounter_run_id IS NOT NULL)",
            params![encounter_id, map_seed],
        )?;
        tx.commit()?;
        Ok(run_ids.into_iter().map(FightSelection::Encounter).collect())
    }

    /// Latch `killed = 1` on the single still-escaped fight of `boss_type` in
    /// `map_seed` closest to a loot bag that proves that boss died. A Mark is a
    /// guaranteed, exclusive main-boss drop, and some bosses (the Head of
    /// Shaitan) always bag without dropping one (see
    /// [`crate::assets::bag_proves_boss_killed`]), so the bag proves the boss died
    /// this instance even when its kill was never observed — the local player
    /// left the fight before the killing blow (nexus / disconnect), the fight was
    /// closed before the boss died, or a party-scaled burst death was never seen.
    ///
    /// Only the closest fight is completed, so a reconnect fragment of the same
    /// instance cannot turn one bag into several kills. Idempotent: it ignores
    /// fights already scored as kills. Returns the completed fight's selection
    /// (`None` when no fight matched yet), so the caller can reconcile its awards
    /// and invalidate an open Combat History view — a completion adds no fight,
    /// so a fight-count poll cannot see it.
    pub fn mark_boss_killed_by_loot(
        &mut self,
        map_seed: i32,
        boss_type: i32,
        timestamp: i64,
    ) -> SqlResult<Option<FightSelection>> {
        self.mark_boss_killed_by_loot_before(map_seed, boss_type, timestamp, None)
    }

    fn mark_boss_killed_by_loot_before(
        &mut self,
        map_seed: i32,
        boss_type: i32,
        timestamp: i64,
        cutoff: Option<i64>,
    ) -> SqlResult<Option<FightSelection>> {
        if map_seed == 0 || boss_type <= 0 {
            return Ok(None);
        }
        let tx = self.conn.savepoint()?;
        if tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM applied_loot_proofs
             WHERE map_seed=?1 AND boss_type=?2 AND timestamp=?3)",
            params![map_seed, boss_type, timestamp],
            |r| r.get::<_, bool>(0),
        )? {
            tx.commit()?;
            return Ok(None);
        }
        let target: Option<(i64, Option<String>)> = tx
            .query_row(
                "SELECT id, encounter_run_id FROM fights
                 WHERE killed = 0 AND map_seed = ?1 AND boss_object_type = ?2
                   AND started_at <= ?3 AND ended_at >= ?4 AND (?6 IS NULL OR id<=?6)
                 ORDER BY ABS(ended_at - ?5) LIMIT 1",
                params![
                    map_seed,
                    boss_type,
                    timestamp + LOOT_LINK_PRE_MS,
                    timestamp - LOOT_LINK_POST_MS,
                    timestamp,
                    cutoff
                ],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        let Some((id, encounter_run_id)) = target else {
            tx.commit()?;
            return Ok(None);
        };
        tx.execute("UPDATE fights SET killed = 1 WHERE id = ?1", params![id])?;
        tx.execute(
            "INSERT INTO applied_loot_proofs(map_seed, boss_type, timestamp) VALUES (?1, ?2, ?3)",
            params![map_seed, boss_type, timestamp],
        )?;
        tx.execute(
            "DELETE FROM pending_loot_proofs WHERE map_seed=?1 AND boss_type=?2 AND timestamp=?3",
            params![map_seed, boss_type, timestamp],
        )?;
        // The bag proves the boss died with the local player in the instance, so a
        // nexus recorded against this fight was a departure they did not make (see
        // `repair_local_nexus_on_completed_fights`). Done here rather than only on
        // the next open, so a card open at the time loses the stale icon at once.
        tx.execute(
            "UPDATE fight_participants SET end_status = 'present'
             WHERE fight_id = ?1 AND is_local = 1 AND end_status = 'nexused'",
            params![id],
        )?;
        tx.commit()?;
        Ok(Some(match encounter_run_id {
            Some(run_id) => FightSelection::Encounter(run_id),
            None => FightSelection::Single(id),
        }))
    }

    /// Delete every recorded fight, participant, and encounter run, then reclaim
    /// the freed pages with `VACUUM` so the database file shrinks on disk.
    pub fn clear_all(&mut self) -> SqlResult<()> {
        {
            let tx = self.conn.transaction()?;
            tx.execute("DELETE FROM fight_participants", [])?;
            tx.execute("DELETE FROM fights", [])?;
            tx.execute("DELETE FROM encounter_runs", [])?;
            tx.execute("DELETE FROM history_cards", [])?;
            tx.execute("DELETE FROM pending_history_cards", [])?;
            tx.execute("DELETE FROM known_players", [])?;
            tx.commit()?;
        }
        // VACUUM cannot run inside a transaction.
        self.conn.execute_batch("VACUUM")?;
        Ok(())
    }

    /// Total on-disk size of the combat history database in bytes, including the
    /// `-wal` and `-shm` sidecar files (WAL mode keeps recent writes there until
    /// a checkpoint). Returns 0 when the file does not yet exist. The database
    /// path is supplied explicitly so no machine-wide default is resolved here.
    pub fn database_size_bytes(path: &Path) -> u64 {
        let mut total = 0u64;
        for suffix in ["", "-wal", "-shm"] {
            let p = if suffix.is_empty() {
                path.to_path_buf()
            } else {
                let mut os = path.to_path_buf().into_os_string();
                os.push(suffix);
                PathBuf::from(os)
            };
            if let Ok(meta) = std::fs::metadata(&p) {
                total += meta.len();
            }
        }
        total
    }

    fn register_card_stat_functions(&self, variants: HashMap<i32, i32>) -> SqlResult<()> {
        use rusqlite::functions::FunctionFlags;

        let standalone_variants = variants.clone();
        // These functions resolve only card headers. Participant comparisons stay
        // in SQL, while the encounter-specific anchor rules remain shared with UI.
        self.conn.create_scalar_function(
            "rh_stat_boss",
            4,
            FunctionFlags::SQLITE_UTF8,
            move |ctx| {
                let dungeon = ctx.get::<String>(0)?;
                let boss = ctx.get::<i32>(1)?;
                let name = display_boss_name(
                    display_variant_of(&standalone_variants, boss),
                    &ctx.get::<String>(2)?,
                );
                Ok(secret_stat_boss(
                    &dungeon,
                    boss,
                    &name,
                    ctx.get::<i32>(3)? != 0,
                ))
            },
        )?;
        self.conn.create_scalar_function(
            "rh_stat_run_boss",
            3,
            FunctionFlags::SQLITE_UTF8,
            move |ctx| {
                let dungeon = ctx.get::<String>(0)?;
                let stored_killed = ctx.get::<i32>(1)? != 0;
                let json = ctx.get::<String>(2)?;
                // type, max HP, start HP, killed, end, start, stored name
                let phases: Vec<(i32, i32, i32, i32, i64, i64, String)> =
                    serde_json::from_str(&json)
                        .map_err(|err| rusqlite::Error::UserFunctionError(Box::new(err)))?;
                let stats: Vec<PhaseStat> = phases
                    .iter()
                    .map(|p| (p.0, p.1, p.2, p.3 != 0, p.4))
                    .collect();
                let (mut boss, _, _, killed) = encounter_card_anchor(
                    &stats,
                    mv_dancer_main(phases.iter().map(|p| (p.0, p.5))),
                    stored_killed,
                );
                let name = encounter_card_name(
                    &dungeon,
                    boss,
                    &phases
                        .iter()
                        .map(|p| (p.0, p.4, p.6.as_str()))
                        .collect::<Vec<_>>(),
                    &variants,
                );
                let mut ordered = phases.iter().collect::<Vec<_>>();
                ordered.sort_by_key(|p| (p.5, p.4));
                if let Some(enc) = ordered
                    .iter()
                    .find_map(|p| crate::assets::encounter_for_boss_type(p.0))
                {
                    if crate::assets::encounter_headline_only(enc.id) {
                        boss = enc.anchor_type;
                    }
                }
                Ok(secret_stat_boss(&dungeon, boss, &name, killed))
            },
        )
    }

    fn apply_card_stat_filters(
        &self,
        query: &FightQuery,
        encounter: bool,
        conds: &mut Vec<String>,
    ) -> SqlResult<()> {
        let mut alternatives = Vec::new();
        if query.filter_close_calls {
            alternatives.push(if encounter {
                "(SELECT COALESCE(SUM(sf.local_close_calls), 0) FROM fights sf
                  WHERE sf.encounter_run_id = r.run_id) > 0"
                    .to_string()
            } else {
                "f.local_close_calls > 0".to_string()
            });
        }
        if query.filter_lone_fighter || query.filter_last_hero || query.filter_most_damage_taken {
            let (anchor, membership) = if encounter {
                (
                    "rh_stat_run_boss(r.dungeon, r.killed,
                        (SELECT json_group_array(json_array(
                            sf.boss_object_type, sf.boss_max_hp, sf.boss_start_hp,
                            sf.killed, sf.ended_at, sf.started_at, sf.boss_name))
                         FROM fights sf WHERE sf.encounter_run_id = r.run_id))",
                    "sf.encounter_run_id = r.run_id",
                )
            } else {
                (
                    "rh_stat_boss(f.dungeon, f.boss_object_type, f.boss_name, f.killed)",
                    "sf.id = f.id",
                )
            };
            let mut markers = Vec::new();
            if query.filter_lone_fighter {
                markers.push(
                    "(MAX(CASE WHEN is_local = 1 THEN anchor_status END) = 2
                      AND MAX(CASE WHEN is_local = 1 THEN damage END) > 0
                      AND COALESCE(MAX(CASE WHEN is_local = 0 THEN damage END), 0) <= 0)",
                );
            }
            if query.filter_last_hero {
                markers.push(
                    "(MAX(CASE WHEN is_local = 1 THEN anchor_status END) = 2
                      AND SUM(is_local = 0 AND anchor_status > 0) > 0
                      AND SUM(is_local = 0 AND anchor_status = 2) = 0)",
                );
            }
            if query.filter_most_damage_taken {
                markers.push(
                    "(MAX(CASE WHEN is_local = 1 THEN damage_taken END) > 0
                      AND SUM(is_local = 0) > 0
                      AND MAX(CASE WHEN is_local = 1 THEN damage_taken END)
                            > MAX(CASE WHEN is_local = 0 THEN damage_taken END))",
                );
            }
            alternatives.push(format!(
                "EXISTS (
                    WITH anchor AS MATERIALIZED (SELECT {anchor} AS boss),
                    participants AS (
                        SELECT (p.is_local != 0) AS is_local,
                               SUM(p.damage) AS damage,
                               SUM(CASE WHEN sf.boss_object_type = anchor.boss
                                   THEN COALESCE(p.damage_taken, 0) ELSE 0 END) AS damage_taken,
                               MAX(CASE WHEN sf.boss_object_type = anchor.boss
                                   THEN CASE p.end_status WHEN 'died' THEN 3
                                        WHEN 'nexused' THEN 1 ELSE 2 END
                                   ELSE 0 END) AS anchor_status
                        FROM anchor CROSS JOIN fights sf
                        JOIN fight_participants p ON p.fight_id = sf.id
                        WHERE anchor.boss IS NOT NULL AND {membership}
                          AND (p.is_local != 0 OR p.provenance != 'unresolved')
                        GROUP BY (p.is_local != 0),
                                 CASE WHEN p.is_local != 0 THEN 0 ELSE p.object_id END
                    )
                    SELECT MAX(is_local) FROM participants
                    HAVING MAX(is_local) = 1 AND ({}))",
                markers.join(" OR ")
            ));
        }
        if !alternatives.is_empty() {
            conds.push(format!("({})", alternatives.join(" OR ")));
        }
        Ok(())
    }

    /// Build filter predicates for the list query (columns prefixed `f.`).
    fn apply_filters(
        query: &FightQuery,
        conds: &mut Vec<String>,
        binds: &mut Vec<Box<dyn rusqlite::ToSql>>,
    ) {
        Self::push_filters(query, conds, binds, "f.");
    }

    /// Build filter predicates for the search query (unqualified columns).
    fn apply_filters_unqualified(
        query: &FightQuery,
        conds: &mut Vec<String>,
        binds: &mut Vec<Box<dyn rusqlite::ToSql>>,
    ) {
        Self::push_filters(query, conds, binds, "");
    }

    fn apply_encounter_filters(
        query: &FightQuery,
        conds: &mut Vec<String>,
        binds: &mut Vec<Box<dyn rusqlite::ToSql>>,
    ) {
        if let Some(after) = query.after {
            conds.push("r.started_at >= ?".to_string());
            binds.push(Box::new(after));
        }
        if let Some(before) = query.before {
            conds.push("r.started_at <= ?".to_string());
            binds.push(Box::new(before));
        }
        if let Some(dungeon) = &query.dungeon {
            conds.push("r.dungeon = ?".to_string());
            binds.push(Box::new(dungeon.clone()));
        }
        if let Some(char_id) = query.char_id {
            conds.push(
                "EXISTS (SELECT 1 FROM fights f
                 WHERE f.encounter_run_id = r.run_id AND f.local_char_id = ?)"
                    .to_string(),
            );
            binds.push(Box::new(char_id));
        }
        if let Some(name) = query.player_name.as_ref().filter(|s| !s.is_empty()) {
            conds.push(
                "EXISTS (SELECT 1 FROM fights f
                 JOIN fight_participants p ON p.fight_id = f.id
                 WHERE f.encounter_run_id = r.run_id AND p.name = ?)"
                    .to_string(),
            );
            binds.push(Box::new(name.clone()));
        }
        if let Some(count) = query.participant_count {
            conds.push(
                "(SELECT COUNT(DISTINCT p.object_id) FROM fights f
                 JOIN fight_participants p ON p.fight_id = f.id
                 WHERE f.encounter_run_id = r.run_id) = ?"
                    .to_string(),
            );
            binds.push(Box::new(count));
        }
        if let Some(boss) = query.boss_object_type {
            // Any variant of the encounter counts, so a reskin suggestion matches
            // a run recorded under the base id (and vice versa).
            let variants = crate::assets::encounter_variant_types(boss);
            conds.push(format!(
                "EXISTS (SELECT 1 FROM fights f
                 WHERE f.encounter_run_id = r.run_id AND f.boss_object_type IN ({}))",
                std::iter::repeat_n("?", variants.len())
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
            for v in variants {
                binds.push(Box::new(v));
            }
        }
        if let Some(groups) = query.groups.as_ref().filter(|g| !g.is_empty()) {
            let placeholders = std::iter::repeat_n("?", groups.len())
                .collect::<Vec<_>>()
                .join(", ");
            conds.push(format!(
                "EXISTS (SELECT 1 FROM fights f
                 WHERE f.encounter_run_id = r.run_id AND f.boss_group IN ({}))",
                placeholders
            ));
            for group in groups {
                binds.push(Box::new(group.clone()));
            }
        }
        if let Some(text) = query
            .text
            .as_ref()
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
        {
            let like = format!("%{}%", text.to_lowercase());
            let canonical_ids = crate::assets::encounter_ids_matching_name(text);
            // Match a reskinned encounter by either name: searching the base name
            // must also surface runs stored under the reskin name and vice versa.
            let mut boss_name_parts = vec![
                "LOWER(f.boss_name) LIKE ?".to_string(),
                "LOWER(f.dungeon) LIKE ?".to_string(),
            ];
            let mut inner_binds: Vec<String> = vec![like.clone(), like.clone()];
            for alias in crate::assets::encounter_alias_names_matching(text) {
                boss_name_parts.push("LOWER(f.boss_name) LIKE ?".to_string());
                inner_binds.push(format!("%{}%", alias.to_lowercase()));
            }
            let mut text_conds = vec![
                "LOWER(r.dungeon) LIKE ?".to_string(),
                format!(
                    "EXISTS (SELECT 1 FROM fights f WHERE f.encounter_run_id = r.run_id
                     AND ({}))",
                    boss_name_parts.join(" OR ")
                ),
            ];
            // Binds must follow the placeholder order in the SQL: the run's
            // dungeon, then the EXISTS subquery's inner matches, then the ids.
            binds.push(Box::new(like.clone()));
            for b in inner_binds {
                binds.push(Box::new(b));
            }
            if !canonical_ids.is_empty() {
                text_conds.push(format!(
                    "r.encounter_id IN ({})",
                    std::iter::repeat_n("?", canonical_ids.len())
                        .collect::<Vec<_>>()
                        .join(", ")
                ));
                for id in canonical_ids {
                    binds.push(Box::new(id.to_string()));
                }
            }
            conds.push(format!("({})", text_conds.join(" OR ")));
        }
    }

    fn push_filters(
        query: &FightQuery,
        conds: &mut Vec<String>,
        binds: &mut Vec<Box<dyn rusqlite::ToSql>>,
        prefix: &str,
    ) {
        let p = prefix;
        if let Some(text) = query
            .text
            .as_ref()
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
        {
            let like = format!("%{}%", text);
            let mut parts = vec![format!("{p}boss_name LIKE ?"), format!("{p}dungeon LIKE ?")];
            binds.push(Box::new(like.clone()));
            binds.push(Box::new(like));
            // Match a reskinned encounter by either of its names: searching the
            // base name must also surface fights stored under the reskin name and
            // vice versa.
            for alias in crate::assets::encounter_alias_names_matching(text) {
                parts.push(format!("{p}boss_name LIKE ?"));
                binds.push(Box::new(format!("%{}%", alias)));
            }
            conds.push(format!("({})", parts.join(" OR ")));
        }
        if let Some(dungeon) = &query.dungeon {
            conds.push(format!("{}dungeon = ?", prefix));
            binds.push(Box::new(dungeon.clone()));
        }
        if let Some(boss) = query.boss_object_type {
            // Filter the whole encounter, not just the selected variant, so one
            // suggestion matches fights recorded under either reskin.
            let variants = crate::assets::encounter_variant_types(boss);
            conds.push(format!(
                "{p}boss_object_type IN ({})",
                std::iter::repeat_n("?", variants.len())
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
            for v in variants {
                binds.push(Box::new(v));
            }
        }
        if let Some(char_id) = query.char_id {
            // Unknown-identity fights (0) are excluded from the character filter.
            conds.push(format!("{}local_char_id = ?", prefix));
            binds.push(Box::new(char_id));
        }
        if let Some(name) = query.player_name.as_ref().filter(|s| !s.is_empty()) {
            // Correlate on the outer fight's id column. The list query aliases
            // `fights` as `f`; `search_fights` uses the unqualified table, so a
            // bare `id` would resolve to `fight_participants.id` inside the
            // subquery -- qualify it explicitly.
            let fight_id = if prefix.is_empty() {
                "fights.id"
            } else {
                "f.id"
            };
            conds.push(format!(
                "EXISTS (SELECT 1 FROM fight_participants p \
                 WHERE p.fight_id = {} AND p.name = ?)",
                fight_id
            ));
            binds.push(Box::new(name.clone()));
        }
        if let Some(count) = query.participant_count {
            let fight_id = if prefix.is_empty() {
                "fights.id"
            } else {
                "f.id"
            };
            conds.push(format!(
                "(SELECT COUNT(*) FROM fight_participants p WHERE p.fight_id = {}) = ?",
                fight_id
            ));
            binds.push(Box::new(count));
        }
        if let Some(after) = query.after {
            conds.push(format!("{}started_at >= ?", prefix));
            binds.push(Box::new(after));
        }
        if let Some(before) = query.before {
            conds.push(format!("{}started_at <= ?", prefix));
            binds.push(Box::new(before));
        }
        if let Some(groups) = query.groups.as_ref().filter(|g| !g.is_empty()) {
            let placeholders = std::iter::repeat_n("?", groups.len())
                .collect::<Vec<_>>()
                .join(", ");
            conds.push(format!("{}boss_group IN ({})", prefix, placeholders));
            for g in groups {
                binds.push(Box::new(g.clone()));
            }
        }
    }

    fn map_participant_row(row: &rusqlite::Row) -> SqlResult<ParticipantRecord> {
        let pet_type: i32 = row.get(17)?;
        let pet = if pet_type > 0 {
            Some(PetInfo {
                pet_type,
                abilities: parse_pet_abilities(row.get::<_, Option<String>>(18)?.as_deref()),
            })
        } else {
            None
        };
        let damage_taken: Option<i64> = row.get(19)?;
        let damage_taken_provenance = row
            .get::<_, Option<String>>(20)?
            .map(|s| DamageTakenProvenance::from_str(&s))
            .unwrap_or(DamageTakenProvenance::Observed);
        let guarded_damage: Option<i64> = row.get(21)?;
        let guarded_hits: Option<i64> = row.get(22)?;
        let damage_blocked: Option<i64> = row.get(23)?;
        let damage_taken_hits: Option<i64> = row.get(24)?;
        let summon_damage: i64 = row.get(25)?;
        let summon_hits: i64 = row.get(26)?;
        Ok(ParticipantRecord {
            object_id: row.get(0)?,
            object_type: row.get(1)?,
            name: row.get(2)?,
            equipment: [row.get(3)?, row.get(4)?, row.get(5)?, row.get(6)?],
            equipment_enchants: parse_enchants(row.get::<_, Option<String>>(7)?.as_deref()),
            damage: row.get(8)?,
            hits: row.get(9)?,
            is_local: row.get::<_, i32>(10)? != 0,
            provenance: DamageProvenance::from_str(&row.get::<_, String>(11)?),
            skin_id: row.get(12)?,
            tex1: row.get::<_, i32>(13)? as u32,
            tex2: row.get::<_, i32>(14)? as u32,
            end_status: ParticipantEndStatus::from_str(
                &row.get::<_, String>(15)?,
                row.get::<_, i32>(16)?,
            ),
            pet,
            damage_taken,
            damage_taken_provenance,
            damage_taken_hits,
            damage_blocked,
            guarded_damage,
            guarded_hits,
            summon_damage,
            summon_hits,
            summons: parse_summons(row.get::<_, Option<String>>(27)?.as_deref()),
            weapons: parse_weapons(row.get::<_, Option<String>>(28)?.as_deref()),
            packet_damage: row.get(29)?,
            packet_hits: row.get::<_, i64>(30)? as u64,
        })
    }

    fn participants_for(&self, fight_id: i64) -> SqlResult<Vec<ParticipantRecord>> {
        let mut stmt = self.conn.prepare(
            r#"SELECT object_id, object_type, name, equip0, equip1, equip2, equip3,
                      enchants, damage, hits, is_local, provenance, skin_id, tex1, tex2,
                      end_status, grave_type, pet_type, pet_abilities, damage_taken,
                      damage_taken_provenance, guarded_damage, guarded_hits, damage_blocked,
                      damage_taken_hits, summon_damage, summon_hits, summons, weapons,
                      packet_damage, packet_hits
               FROM fight_participants WHERE fight_id = ?1 ORDER BY damage DESC, hits DESC"#,
        )?;
        let rows = stmt.query_map(params![fight_id], Self::map_participant_row)?;
        rows.collect()
    }

    fn participants_for_batch(
        &self,
        fight_ids: &[i64],
    ) -> SqlResult<HashMap<i64, Vec<ParticipantRecord>>> {
        let mut out: HashMap<i64, Vec<ParticipantRecord>> = HashMap::new();
        if fight_ids.is_empty() {
            return Ok(out);
        }
        for chunk in fight_ids.chunks(900) {
            let placeholders = std::iter::repeat_n("?", chunk.len())
                .collect::<Vec<_>>()
                .join(", ");
            let sql = format!(
                "SELECT object_id, object_type, name, equip0, equip1, equip2, equip3,
                        enchants, damage, hits, is_local, provenance, skin_id, tex1, tex2,
                        end_status, grave_type, pet_type, pet_abilities, damage_taken,
                        damage_taken_provenance, guarded_damage, guarded_hits, damage_blocked,
                        damage_taken_hits, summon_damage, summon_hits, summons, weapons,
                        packet_damage, packet_hits, fight_id
                 FROM fight_participants
                 WHERE fight_id IN ({placeholders})
                 ORDER BY fight_id ASC, damage DESC, hits DESC"
            );
            let mut stmt = self.conn.prepare(&sql)?;
            let params = rusqlite::params_from_iter(chunk.iter());
            for row in stmt.query_map(params, |row| {
                let fid: i64 = row.get(31)?;
                Ok((fid, Self::map_participant_row(row)?))
            })? {
                let (fid, rec) = row?;
                out.entry(fid).or_default().push(rec);
            }
        }
        Ok(out)
    }

    /// Total number of stored fights.
    pub fn fight_count(&self) -> SqlResult<i64> {
        self.conn
            .query_row("SELECT COUNT(*) FROM fights", [], |row| row.get(0))
    }

    /// Delete a single fight and its participant rows. Requires a writer
    /// connection (participants are removed explicitly so the delete does not
    /// depend on the `foreign_keys` pragma being enabled).
    pub fn delete_fight(&self, fight_id: i64) -> SqlResult<()> {
        self.conn.execute(
            "DELETE FROM fight_participants WHERE fight_id = ?1",
            [fight_id],
        )?;
        self.conn
            .execute("DELETE FROM fights WHERE id = ?1", [fight_id])?;
        let key = format!("S{fight_id}");
        self.conn
            .execute("DELETE FROM history_cards WHERE card_key = ?1", [&key])?;
        self.conn.execute(
            "DELETE FROM pending_history_cards WHERE card_key = ?1",
            [&key],
        )?;
        Ok(())
    }

    /// Distinct dungeon names across all recorded fights (for search suggestions).
    pub fn distinct_dungeons(&self) -> SqlResult<Vec<String>> {
        if self.history_cards_ready()? {
            return self.distinct_dungeons_cards();
        }
        let mut stmt = self.conn.prepare(
            "SELECT DISTINCT dungeon FROM fights \
             WHERE dungeon IS NOT NULL AND dungeon <> '' ORDER BY dungeon",
        )?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        rows.collect()
    }

    /// Distinct bosses `(object_type, name)` across all recorded fights.
    pub fn distinct_bosses(&self) -> SqlResult<Vec<(i32, String)>> {
        // Each (object_type, name) with when it was last fought, so the seasonal
        // reskin variants of one encounter collapse to a single suggestion,
        // labelled by the most recently fought variant (the season actually in
        // play). The Marble Colossus survival phases share an object type and so
        // collapse too, with the phase suffix stripped.
        let mut stmt = self.conn.prepare(
            "SELECT boss_object_type, boss_name, MAX(started_at) AS latest \
             FROM fights WHERE boss_object_type <> 0 AND boss_name <> '' \
             GROUP BY boss_object_type, boss_name",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok((
                row.get::<_, i32>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
            ))
        })?;
        // (latest_started, variant object_type, stored name)
        let mut by_canonical: std::collections::HashMap<i32, (i64, i32, String)> =
            std::collections::HashMap::new();
        for row in rows {
            let (obj_type, name, latest) = row?;
            let name = strip_boss_phase_suffix(&name).to_string();
            let canonical = crate::assets::encounter_canonical_type(obj_type);
            by_canonical
                .entry(canonical)
                .and_modify(|entry| {
                    if latest > entry.0 {
                        *entry = (latest, obj_type, name.clone());
                    }
                })
                .or_insert((latest, obj_type, name));
        }
        let manager = crate::assets::get_asset_manager();
        let mut out: Vec<(i32, String)> = by_canonical
            .into_iter()
            .map(|(_, (_, obj_type, stored))| {
                // Key by the most recently fought variant so its sprite (the
                // reskin during the season) is shown; name it from the live asset
                // so the tag carries the current seasonal name.
                let name = manager.object_name(obj_type).unwrap_or(stored);
                (obj_type, name)
            })
            .collect();
        out.sort_by(|a, b| a.1.to_lowercase().cmp(&b.1.to_lowercase()));
        Ok(out)
    }

    /// Distinct participant IGNs across all recorded fights (for player search
    /// suggestions), each paired with the sprite id and dye textures of the
    /// character they were most recently seen as. Synthetic roster placeholders
    /// ('You' for an unresolved local player, 'Unknown' for unresolved attackers)
    /// are excluded. Returns `(name, sprite_id, tex1, tex2)`.
    pub fn distinct_players(&self) -> SqlResult<Vec<(String, i32, u32, u32)>> {
        if self.history_cards_ready()? {
            return self.distinct_players_known();
        }
        let mut stmt = self.conn.prepare(
            "SELECT name, CASE WHEN skin_id > 0 THEN skin_id ELSE object_type END, tex1, tex2 \
             FROM ( \
                SELECT p.name AS name, p.object_type AS object_type, p.skin_id AS skin_id, \
                       p.tex1 AS tex1, p.tex2 AS tex2, \
                       ROW_NUMBER() OVER ( \
                           PARTITION BY p.name ORDER BY f.ended_at DESC, f.id DESC \
                       ) AS rn \
                FROM fight_participants p \
                JOIN fights f ON f.id = p.fight_id \
                WHERE p.name <> '' AND p.name NOT IN ('You', 'Unknown') \
             ) WHERE rn = 1 \
             ORDER BY name COLLATE NOCASE",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i32>(1)?,
                row.get::<_, i32>(2)? as u32,
                row.get::<_, i32>(3)? as u32,
            ))
        })?;
        rows.collect()
    }

    /// Distinct participant counts present across all stored cards, ascending.
    /// Backs the player-count search suggestions. Standalone fights count all
    /// participant rows; grouped encounters count distinct object ids across
    /// phases, matching the count shown on each card. Zero is excluded.
    pub fn distinct_participant_counts(&self) -> SqlResult<Vec<i64>> {
        if self.history_cards_ready()? {
            return self.distinct_participant_counts_cards();
        }
        let mut set = std::collections::BTreeSet::new();
        let mut stmt = self.conn.prepare(
            "SELECT COUNT(*) FROM fight_participants p
             JOIN fights f ON f.id = p.fight_id
             WHERE f.encounter_run_id IS NULL GROUP BY f.id",
        )?;
        for row in stmt.query_map([], |r| r.get::<_, i64>(0))? {
            set.insert(row?);
        }
        let mut stmt = self.conn.prepare(
            "SELECT COUNT(DISTINCT p.object_id) FROM fights f
             JOIN fight_participants p ON p.fight_id = f.id
             WHERE f.encounter_run_id IS NOT NULL GROUP BY f.encounter_run_id",
        )?;
        for row in stmt.query_map([], |r| r.get::<_, i64>(0))? {
            set.insert(row?);
        }
        set.remove(&0);
        Ok(set.into_iter().collect())
    }
}

/// Serialize per-slot equipment enchants for storage: four slots joined by `;`,
/// with each slot's ids joined by `,` (e.g. `"1,2;;3;"`). Round-trips via
/// [`parse_enchants`].
fn serialize_enchants(enchants: &[Vec<u16>; 4]) -> String {
    enchants
        .iter()
        .map(|slot| {
            slot.iter()
                .map(|id| id.to_string())
                .collect::<Vec<_>>()
                .join(",")
        })
        .collect::<Vec<_>>()
        .join(";")
}

/// Parse the stored enchant string back into four slots. A `None`/empty value
/// (legacy rows) yields four empty slots; missing trailing slots are padded and
/// segments past slot 3 are ignored; unparseable ids are skipped.
fn parse_enchants(data: Option<&str>) -> [Vec<u16>; 4] {
    let data = match data {
        Some(d) if !d.is_empty() => d,
        _ => return Default::default(),
    };
    let mut slots = data.split(';');
    std::array::from_fn(|_| {
        slots
            .next()
            .map(|slot| {
                slot.split(',')
                    .filter_map(|id| id.trim().parse::<u16>().ok())
                    .collect()
            })
            .unwrap_or_default()
    })
}

/// Serialize pet ability type ids as a comma-separated string.
fn serialize_pet_abilities(abilities: &[i32]) -> String {
    abilities
        .iter()
        .map(|id| id.to_string())
        .collect::<Vec<_>>()
        .join(",")
}

/// Serialize the per-summon breakdown as one compact line per summon:
/// `object_id,pet_type,is_pet,damage,hits,object_type,source_item,source_enchants`,
/// joined by `;` (enchants `:`-joined). Kept as text rather than JSON so a legacy
/// value or a partial write can never fail to parse into the participant row.
/// `object_type` and then the source are appended last so rows written before
/// each existed still read: a short line leaves it 0.
fn serialize_summons(summons: &[SummonContribution]) -> Option<String> {
    if summons.is_empty() {
        return None;
    }
    Some(
        summons
            .iter()
            .map(|s| {
                format!(
                    "{},{},{},{},{},{},{},{}",
                    s.object_id,
                    s.pet_type,
                    s.is_pet as i32,
                    s.damage,
                    s.hits,
                    s.object_type,
                    s.source_item,
                    s.source_enchants
                        .iter()
                        .map(|e| e.to_string())
                        .collect::<Vec<_>>()
                        .join(":")
                )
            })
            .collect::<Vec<_>>()
            .join(";"),
    )
}

/// Parse the stored summon string back into a breakdown. Malformed or missing
/// values yield an empty list rather than an error, so old rows read cleanly.
fn parse_summons(data: Option<&str>) -> Vec<SummonContribution> {
    let data = match data {
        Some(d) if !d.is_empty() => d,
        _ => return Vec::new(),
    };
    data.split(';')
        .filter_map(|entry| {
            let mut parts = entry.split(',');
            let object_id = parts.next()?.trim().parse::<i32>().ok()?;
            let pet_type = parts.next()?.trim().parse::<i32>().unwrap_or(0);
            let is_pet = parts.next()?.trim() != "0";
            let damage = parts.next()?.trim().parse::<i64>().unwrap_or(0);
            let hits = parts.next()?.trim().parse::<u64>().unwrap_or(0);
            // Absent in rows written before the entity's own type was stored.
            let object_type = parts
                .next()
                .and_then(|v| v.trim().parse::<i32>().ok())
                .unwrap_or(0);
            // The item that created it, and its enchants (": "-free, `:` joined),
            // absent in rows written before the source was resolved.
            let source_item = parts
                .next()
                .and_then(|v| v.trim().parse::<i32>().ok())
                .unwrap_or(0);
            let source_enchants = parts
                .next()
                .map(|v| {
                    v.trim()
                        .split(':')
                        .filter_map(|e| e.trim().parse::<u16>().ok())
                        .collect()
                })
                .unwrap_or_default();
            Some(SummonContribution {
                object_id,
                pet_type,
                is_pet,
                object_type,
                source_item,
                source_enchants,
                damage,
                hits,
            })
        })
        .collect()
}

#[cfg(test)]
mod summon_codec_tests {
    use super::{parse_summons, serialize_summons};
    use crate::combat::types::SummonContribution;

    /// The entity's own object type rides along with the rest of the row, so the
    /// UI can name and draw a summoned creature ("Summon Pocket Rat", 0x4683)
    /// instead of labelling every row "Summon"; the item that created it rides
    /// along too, so a row names one source rather than the catalog's list.
    #[test]
    fn the_object_type_and_source_round_trip() {
        let summons = vec![SummonContribution {
            object_id: 157,
            pet_type: 0,
            is_pet: false,
            object_type: 0x4683,
            source_item: 0x3849,
            source_enchants: vec![338, 1457],
            damage: 1530,
            hits: 45,
        }];
        let encoded = serialize_summons(&summons).expect("a non-empty list encodes");
        assert_eq!(encoded, "157,0,0,1530,45,18051,14409,338:1457");
        let decoded = parse_summons(Some(&encoded));
        assert_eq!(decoded.len(), 1);
        assert_eq!(decoded[0].object_type, 0x4683);
        assert_eq!(decoded[0].source_item, 0x3849);
        assert_eq!(decoded[0].source_enchants, vec![338, 1457]);
        assert_eq!(decoded[0].damage, 1530);
        assert_eq!(decoded[0].hits, 45);
    }

    /// Rows written before the type was stored are five fields wide and must keep
    /// parsing: the missing sixth reads as 0, which is what the UI treats as "no
    /// type to show" and falls back to the generic label.
    #[test]
    fn a_legacy_row_without_the_type_still_parses() {
        let decoded = parse_summons(Some("157,12345,1,1530,45"));
        assert_eq!(decoded.len(), 1);
        assert_eq!(decoded[0].object_id, 157);
        assert_eq!(decoded[0].pet_type, 12_345);
        assert!(decoded[0].is_pet);
        assert_eq!(decoded[0].object_type, 0);
        // Six fields: the type is there but the source is not.
        let typed = parse_summons(Some("157,0,0,1530,45,18051"));
        assert_eq!(typed[0].object_type, 0x4683);
        assert_eq!(typed[0].source_item, 0);
        assert!(typed[0].source_enchants.is_empty());
    }
}

/// Serialize the per-weapon breakdown as one compact line per weapon:
/// `weapon_id,damage,hits,enchant:enchant:...`, joined by `;`. Same rationale as
/// the summon string: text that can never fail to parse.
fn serialize_weapons(weapons: &[WeaponContribution]) -> Option<String> {
    if weapons.is_empty() {
        return None;
    }
    Some(
        weapons
            .iter()
            .map(|w| {
                let enchants = w
                    .enchants
                    .iter()
                    .map(|e| e.to_string())
                    .collect::<Vec<_>>()
                    .join(":");
                // A fifth field carries the per-pattern breakdown as
                // `projectileId:enchant:damage:hits` groups joined by `|`, where
                // enchant id 0 means "no enchant identified". Rows written before
                // it existed simply end at the enchant list.
                let patterns = w
                    .patterns
                    .iter()
                    .map(|p| {
                        format!(
                            "{}:{}:{}:{}",
                            p.projectile_id,
                            p.enchant_id.unwrap_or(0),
                            p.damage,
                            p.hits
                        )
                    })
                    .collect::<Vec<_>>()
                    .join("|");
                // A sixth field carries the Lethal Strike subset as
                // `item:damage:hits` groups, one per cloak.
                let ls =
                    w.ls.iter()
                        .map(|l| format!("{}:{}:{}", l.item_id, l.damage, l.hits))
                        .collect::<Vec<_>>()
                        .join("|");
                // A seventh field carries weapon-shot procs from other equipped
                // items as `item:damage:hits` groups. Same optionality.
                let procs = w
                    .item_procs
                    .iter()
                    .map(|p| format!("{}:{}:{}", p.item_id, p.damage, p.hits))
                    .collect::<Vec<_>>()
                    .join("|");
                format!(
                    "{},{},{},{},{},{},{}",
                    w.weapon_id, w.damage, w.hits, enchants, patterns, ls, procs
                )
            })
            .collect::<Vec<_>>()
            .join(";"),
    )
}

/// Parse the stored weapon breakdown. Malformed or missing values yield an empty
/// list rather than an error, so old rows read cleanly.
fn parse_weapons(data: Option<&str>) -> Vec<WeaponContribution> {
    let data = match data {
        Some(d) if !d.is_empty() => d,
        _ => return Vec::new(),
    };
    data.split(';')
        .filter_map(|entry| {
            let mut parts = entry.split(',');
            let weapon_id = parts.next()?.trim().parse::<i32>().ok()?;
            let damage = parts.next()?.trim().parse::<i64>().unwrap_or(0);
            let hits = parts.next()?.trim().parse::<u64>().unwrap_or(0);
            let enchants = parts
                .next()
                .unwrap_or("")
                .split(':')
                .filter_map(|e| e.trim().parse::<u16>().ok())
                .collect();
            // Fifth field: `projectileId:enchant:damage:hits` groups. Absent in rows
            // written before the pattern breakdown existed, which parse to an
            // empty list. A legacy three-field group (`enchant:damage:hits`) is
            // accepted too, with the pattern unknown.
            let patterns = parts
                .next()
                .unwrap_or("")
                .split('|')
                .filter_map(|entry| {
                    let fields: Vec<&str> = entry.split(':').collect();
                    let (projectile_id, enchant_id, damage, hits) = match fields.len() {
                        4 => (
                            fields[0].trim().parse::<i32>().ok()?,
                            fields[1].trim().parse::<u16>().ok()?,
                            fields[2].trim().parse::<i64>().unwrap_or(0),
                            fields[3].trim().parse::<u64>().unwrap_or(0),
                        ),
                        3 => (
                            -1,
                            fields[0].trim().parse::<u16>().ok()?,
                            fields[1].trim().parse::<i64>().unwrap_or(0),
                            fields[2].trim().parse::<u64>().unwrap_or(0),
                        ),
                        _ => return None,
                    };
                    Some(PatternContribution {
                        projectile_id,
                        enchant_id: (enchant_id != 0).then_some(enchant_id),
                        damage,
                        hits,
                    })
                })
                .collect();
            let ls = parts
                .next()
                .unwrap_or("")
                .split('|')
                .filter_map(|entry| {
                    let fields: Vec<&str> = entry.split(':').collect();
                    match fields.len() {
                        3 => Some(LethalStrikeContribution {
                            item_id: fields[0].trim().parse::<i32>().ok()?,
                            damage: fields[1].trim().parse::<i64>().unwrap_or(0),
                            hits: fields[2].trim().parse::<u64>().unwrap_or(0),
                        }),
                        // A pair is the pre-cloak-split form: damage:hits.
                        2 => Some(LethalStrikeContribution {
                            item_id: 0,
                            damage: fields[0].trim().parse::<i64>().unwrap_or(0),
                            hits: fields[1].trim().parse::<u64>().unwrap_or(0),
                        }),
                        _ => None,
                    }
                })
                .collect();
            let item_procs = parts
                .next()
                .unwrap_or("")
                .split('|')
                .filter_map(|entry| {
                    let mut f = entry.split(':');
                    Some(ItemProcContribution {
                        item_id: f.next()?.trim().parse::<i32>().ok()?,
                        damage: f.next()?.trim().parse::<i64>().unwrap_or(0),
                        hits: f.next()?.trim().parse::<u64>().unwrap_or(0),
                    })
                })
                .collect();
            Some(WeaponContribution {
                weapon_id,
                enchants,
                damage,
                hits,
                patterns,
                ls,
                item_procs,
            })
        })
        .collect()
}

/// Serialize the local player's boost windows as one compact line per window:
/// `start,end,stat,from,to,source`, joined by `;`. The stat and source are free
/// text, so both are escaped (`\t` for the field separator inside them is not
/// needed: the stat never contains a comma and the source is ours).
fn serialize_boosts(boosts: &[BoostWindow]) -> Option<String> {
    if boosts.is_empty() {
        return None;
    }
    Some(
        boosts
            .iter()
            .map(|b| {
                // A seventh field carries the resolved source item id when there is
                // one; rows written before it existed simply end at the source.
                let mut line = format!(
                    "{},{},{},{},{},{}",
                    b.start_offset_ms,
                    b.end_offset_ms,
                    b.stat.replace(',', " "),
                    b.from,
                    b.to,
                    b.source.replace(',', " ")
                );
                if let Some(id) = b.source_item {
                    line.push_str(&format!(",{id}"));
                }
                line
            })
            .collect::<Vec<_>>()
            .join(";"),
    )
}

/// Serialize dungeon modifier tokens as a `;`-separated list. Tokens are
/// uppercase alphanumerics, and `;` matches the MapInfo wire separator.
fn serialize_mods(mods: &[String]) -> String {
    mods.join(";")
}

/// Parse a stored `mods` column. `NULL` (rows recorded before mod tracking) and
/// empty strings both yield an empty list.
fn parse_mods(data: Option<&str>) -> Vec<String> {
    data.map(|d| {
        d.split(';')
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .map(str::to_string)
            .collect()
    })
    .unwrap_or_default()
}

/// Parse the stored boost windows. Malformed lines are skipped rather than
/// failing the read, so a partially written row cannot hide the whole fight.
fn parse_boosts(data: Option<&str>) -> Vec<BoostWindow> {
    let data = match data {
        Some(d) if !d.is_empty() => d,
        _ => return Vec::new(),
    };
    data.split(';')
        .filter_map(|entry| {
            let parts: Vec<&str> = entry.splitn(7, ',').collect();
            if parts.len() < 6 {
                return None;
            }
            Some(BoostWindow {
                start_offset_ms: parts[0].trim().parse::<i64>().ok()?,
                end_offset_ms: parts[1].trim().parse::<i64>().ok()?,
                stat: parts[2].to_string(),
                from: parts[3].trim().parse::<i32>().unwrap_or(0),
                to: parts[4].trim().parse::<i32>().unwrap_or(0),
                source: parts[5].to_string(),
                source_item: parts.get(6).and_then(|v| v.trim().parse::<i32>().ok()),
            })
        })
        .collect()
}

/// Serialize the local player's ability activations as one compact line each:
/// `start,window,item_id,damage,hits,enchant:enchant:...,form_skin` (the last
/// field is 0 for the normal mode and for records written before sigil forms
/// were tracked).
fn serialize_abilities(abilities: &[AbilityActivation]) -> Option<String> {
    if abilities.is_empty() {
        return None;
    }
    Some(
        abilities
            .iter()
            .map(|a| {
                let enchants = a
                    .enchants
                    .iter()
                    .map(|e| e.to_string())
                    .collect::<Vec<_>>()
                    .join(":");
                format!(
                    "{},{},{},{},{},{},{}",
                    a.start_offset_ms,
                    a.window_ms,
                    a.item_id,
                    a.damage,
                    a.hits,
                    enchants,
                    a.form_skin.unwrap_or(0)
                )
            })
            .collect::<Vec<_>>()
            .join(";"),
    )
}

/// Parse the stored ability activations, skipping malformed lines.
fn parse_abilities(data: Option<&str>) -> Vec<AbilityActivation> {
    let data = match data {
        Some(d) if !d.is_empty() => d,
        _ => return Vec::new(),
    };
    data.split(';')
        .filter_map(|entry| {
            let mut parts = entry.split(',');
            let start_offset_ms = parts.next()?.trim().parse::<i64>().ok()?;
            let window_ms = parts.next()?.trim().parse::<i64>().unwrap_or(0);
            let item_id = parts.next()?.trim().parse::<i32>().ok()?;
            let damage = parts.next()?.trim().parse::<i64>().unwrap_or(0);
            let hits = parts.next()?.trim().parse::<u64>().unwrap_or(0);
            let enchants = parts
                .next()
                .unwrap_or("")
                .split(':')
                .filter_map(|e| e.trim().parse::<u16>().ok())
                .collect();
            // Trailing form skin (0/absent for the normal mode and for records
            // written before sigil forms were tracked).
            let form_skin = parts
                .next()
                .and_then(|v| v.trim().parse::<i32>().ok())
                .filter(|&v| v > 0);
            Some(AbilityActivation {
                item_id,
                enchants,
                start_offset_ms,
                window_ms,
                damage,
                hits,
                form_skin,
            })
        })
        .collect()
}

/// Parse the stored pet ability string back into ability type ids. A
/// `None`/empty value yields an empty vec; unparseable ids are skipped.
fn parse_pet_abilities(data: Option<&str>) -> Vec<i32> {
    match data {
        Some(d) if !d.is_empty() => d
            .split(',')
            .filter_map(|id| id.trim().parse::<i32>().ok())
            .collect(),
        _ => Vec::new(),
    }
}

/// Aggregate a set of phase fights into one participant roster.
///
/// Local hits merge under a single entry (there is only one local player); remote
/// participants merge by `(object_id, name)` which is stable within a run's map
/// instance. Damage and hits sum; the equipment shown is from the phase where the
/// participant dealt the most damage; provenance is reduced worst-case so the
/// encounter total never over-claims accuracy (all-pending -> SelfPending,
/// all-exact -> SelfComputed, any mix or partial -> SelfPartial; remote stays
/// Observed).
/// Combine two end-statuses when aggregating a participant across grouped phases.
/// Priority is `Died` > `Present` > `Nexused`: a correlated grave (positive death
/// evidence) always wins, otherwise being present at the end of any phase beats a
/// nexused/out-of-range flag from another phase (e.g. a side object that finalized
/// by timeout after the boss died).
fn combine_end_status(a: ParticipantEndStatus, b: ParticipantEndStatus) -> ParticipantEndStatus {
    use ParticipantEndStatus::*;
    match (a, b) {
        (Died { .. }, _) => a,
        (_, Died { .. }) => b,
        (Present, _) | (_, Present) => Present,
        _ => Nexused,
    }
}

fn aggregate_roster(phases: &[FightRecord]) -> Vec<ParticipantRecord> {
    use std::collections::HashMap;

    struct Accum {
        rec: ParticipantRecord,
        best_equip_damage: i64,
        self_pending: u32,
        self_partial: u32,
        self_computed: u32,
        self_reconciled: u32,
        self_server_reconciled: u32,
        self_estimated: u32,
        taken_sum: i64,
        taken_any: bool,
        taken_partial: bool,
        taken_estimated: bool,
        hits_taken_sum: i64,
        hits_taken_any: bool,
        blocked_sum: i64,
        blocked_any: bool,
        guarded_dmg_sum: i64,
        guarded_hits_sum: i64,
        guarded_any: bool,
    }

    let mut by_key: HashMap<(bool, i32, String), Accum> = HashMap::new();
    for phase in phases {
        for p in &phase.participants {
            // Local player collapses to one key; remotes key by (object_id, name).
            let key = if p.is_local {
                (true, 0, String::new())
            } else {
                (false, p.object_id, p.name.clone())
            };
            let entry = by_key.entry(key).or_insert_with(|| Accum {
                rec: ParticipantRecord {
                    object_id: p.object_id,
                    object_type: p.object_type,
                    skin_id: p.skin_id,
                    tex1: p.tex1,
                    tex2: p.tex2,
                    name: p.name.clone(),
                    equipment: p.equipment,
                    equipment_enchants: p.equipment_enchants.clone(),
                    damage: 0,
                    hits: 0,
                    is_local: p.is_local,
                    provenance: p.provenance,
                    end_status: p.end_status,
                    pet: p.pet.clone(),
                    damage_taken: None,
                    damage_taken_provenance: DamageTakenProvenance::Observed,
                    damage_taken_hits: None,
                    damage_blocked: None,
                    guarded_damage: None,
                    guarded_hits: None,
                    summon_damage: 0,
                    summon_hits: 0,
                    summons: Vec::new(),
                    weapons: Vec::new(),
                    packet_damage: 0,
                    packet_hits: 0,
                },
                best_equip_damage: i64::MIN,
                self_pending: 0,
                self_partial: 0,
                self_computed: 0,
                self_reconciled: 0,
                self_server_reconciled: 0,
                self_estimated: 0,
                taken_sum: 0,
                taken_any: false,
                taken_partial: false,
                taken_estimated: false,
                hits_taken_sum: 0,
                hits_taken_any: false,
                blocked_sum: 0,
                blocked_any: false,
                guarded_dmg_sum: 0,
                guarded_hits_sum: 0,
                guarded_any: false,
            });
            entry.rec.damage += p.damage;
            entry.rec.hits += p.hits;
            entry.rec.summon_damage += p.summon_damage;
            entry.rec.summon_hits += p.summon_hits;
            entry.rec.packet_damage += p.packet_damage;
            entry.rec.packet_hits += p.packet_hits;
            // Summons are keyed by object id, which is stable across the phases of
            // one run for the same pet; summons of different ids (gear summons
            // resummoned per phase) accumulate separately and are re-ranked below.
            for s in &p.summons {
                match entry
                    .rec
                    .summons
                    .iter_mut()
                    .find(|e| e.object_id == s.object_id)
                {
                    Some(existing) => {
                        existing.damage += s.damage;
                        existing.hits += s.hits;
                        existing.is_pet = existing.is_pet || s.is_pet;
                        if s.pet_type != 0 {
                            existing.pet_type = s.pet_type;
                        }
                        if s.object_type != 0 {
                            existing.object_type = s.object_type;
                        }
                        // The item that created it does not change between phases.
                        if s.source_item != 0 {
                            existing.source_item = s.source_item;
                            if !s.source_enchants.is_empty() {
                                existing.source_enchants = s.source_enchants.clone();
                            }
                        }
                    }
                    None => entry.rec.summons.push(s.clone()),
                }
            }
            // Weapons are keyed by item id + its enchants, which is stable across
            // a run's phases, so the same weapon's phases accumulate into one row.
            for w in &p.weapons {
                match entry
                    .rec
                    .weapons
                    .iter_mut()
                    .find(|e| e.weapon_id == w.weapon_id && e.enchants == w.enchants)
                {
                    Some(existing) => {
                        existing.damage += w.damage;
                        existing.hits += w.hits;
                    }
                    None => entry.rec.weapons.push(w.clone()),
                }
            }
            // Combine end-status across phases with priority Died > Present >
            // Nexused. A participant present at the end of any phase was there
            // (side objects such as Nest hives finalize by timeout ~10s after the
            // boss dies and would otherwise flag every still-present player as
            // nexused); a correlated grave (Died) is positive evidence that wins.
            entry.rec.end_status = combine_end_status(entry.rec.end_status, p.end_status);
            if p.damage > entry.best_equip_damage {
                entry.best_equip_damage = p.damage;
                entry.rec.equipment = p.equipment;
                entry.rec.equipment_enchants = p.equipment_enchants.clone();
                entry.rec.object_type = p.object_type;
                entry.rec.skin_id = p.skin_id;
                entry.rec.tex1 = p.tex1;
                entry.rec.tex2 = p.tex2;
            }
            // Carry a pet forward from any phase that has one (prefer keeping an
            // existing match over a later None).
            if entry.rec.pet.is_none() && p.pet.is_some() {
                entry.rec.pet = p.pet.clone();
            }
            if entry.rec.name.is_empty() && !p.name.is_empty() {
                entry.rec.name = p.name.clone();
            }
            match p.provenance {
                DamageProvenance::SelfPending => entry.self_pending += 1,
                DamageProvenance::SelfPartial => entry.self_partial += 1,
                DamageProvenance::SelfComputed => entry.self_computed += 1,
                DamageProvenance::SelfReconciled => entry.self_reconciled += 1,
                DamageProvenance::SelfServerReconciled => entry.self_server_reconciled += 1,
                DamageProvenance::SelfEstimated => entry.self_estimated += 1,
                // Sticky across grouped phases: if the local player was absent at
                // the start of any phase, the remote figure stays partial.
                DamageProvenance::PartiallyObserved => {
                    entry.rec.provenance = DamageProvenance::PartiallyObserved;
                }
                _ => {}
            }
            if let Some(dt) = p.damage_taken {
                entry.taken_sum += dt;
                entry.taken_any = true;
                match p.damage_taken_provenance {
                    DamageTakenProvenance::Partial => entry.taken_partial = true,
                    DamageTakenProvenance::Estimated => entry.taken_estimated = true,
                    DamageTakenProvenance::Observed => {}
                }
            }
            // Hits taken add up across the run's phases, so a player who was
            // never hit in one phase is not read as never hit in the run.
            if let Some(h) = p.damage_taken_hits {
                entry.hits_taken_sum += h as i64;
                entry.hits_taken_any = true;
            }
            if let Some(db) = p.damage_blocked {
                entry.blocked_sum += db;
                entry.blocked_any = true;
            }
            if let Some(gd) = p.guarded_damage {
                entry.guarded_dmg_sum += gd;
                entry.guarded_any = true;
            }
            if let Some(gh) = p.guarded_hits {
                entry.guarded_hits_sum += gh;
                entry.guarded_any = true;
            }
        }
    }

    let mut roster: Vec<ParticipantRecord> = by_key
        .into_values()
        .map(|mut a| {
            if a.rec.is_local {
                let confident = a.self_computed
                    + a.self_reconciled
                    + a.self_server_reconciled
                    + a.self_estimated;
                let total = a.self_pending + a.self_partial + confident;
                a.rec.provenance = if a.self_partial > 0 || (a.self_pending > 0 && confident > 0) {
                    DamageProvenance::SelfPartial
                } else if a.self_estimated > 0 {
                    DamageProvenance::SelfEstimated
                } else if total > 0 && a.self_pending == total {
                    DamageProvenance::SelfPending
                } else if a.self_server_reconciled > 0 {
                    DamageProvenance::SelfServerReconciled
                } else if a.self_reconciled > 0 {
                    DamageProvenance::SelfReconciled
                } else {
                    DamageProvenance::SelfComputed
                };
            }
            if a.taken_any {
                a.rec.damage_taken = Some(a.taken_sum);
                a.rec.damage_taken_provenance = if a.taken_partial {
                    DamageTakenProvenance::Partial
                } else if a.taken_estimated {
                    DamageTakenProvenance::Estimated
                } else {
                    DamageTakenProvenance::Observed
                };
            } else {
                a.rec.damage_taken = None;
            }
            if a.hits_taken_any {
                a.rec.damage_taken_hits = Some(a.hits_taken_sum.max(0));
            }
            a.rec.damage_blocked = if a.blocked_any {
                Some(a.blocked_sum)
            } else {
                None
            };
            if a.guarded_any {
                a.rec.guarded_damage = Some(a.guarded_dmg_sum);
                a.rec.guarded_hits = Some(a.guarded_hits_sum);
            }
            a.rec
                .summons
                .sort_by(|x, y| y.damage.cmp(&x.damage).then(y.hits.cmp(&x.hits)));
            a.rec
                .weapons
                .sort_by(|x, y| y.damage.cmp(&x.damage).then(y.hits.cmp(&x.hits)));
            a.rec
        })
        .collect();
    roster.sort_by(|a, b| b.damage.cmp(&a.damage).then(b.hits.cmp(&a.hits)));
    roster
}

/// Whether an encounter phase is an "add-on" rather than a big boss: an
/// aggregated aux summary row (minions/keys/segments) or a treasure crate. These
/// overlap the main boss fight in wall-clock, so they are excluded from active
/// combat time.
fn is_addon_phase(p: &FightRecord) -> bool {
    crate::assets::aux_target_for_type(p.boss_object_type).is_some()
        || crate::assets::is_treasure_crate_type(p.boss_object_type)
}

/// Merge several phases' boost windows into one record's timebase, shifting each
/// phase's offsets by its start relative to the merged start (so a merged row's
/// timeline reads against its own start, not a phase's).
fn merge_boost_windows(started_at: i64, group: &[FightRecord]) -> Vec<BoostWindow> {
    let mut out: Vec<BoostWindow> = Vec::new();
    for g in group {
        let shift = (g.started_at - started_at).max(0);
        for b in &g.boosts {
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

/// Merge several phases' ability activations, shifted like the boost windows.
fn merge_ability_activations(started_at: i64, group: &[FightRecord]) -> Vec<AbilityActivation> {
    let mut out: Vec<AbilityActivation> = Vec::new();
    for g in group {
        let shift = (g.started_at - started_at).max(0);
        for a in &g.abilities {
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

/// Collapse phases that map to the same aggregated aux target (e.g. every Royal
/// Crab of a Crab Sovereign fight) into a single merged phase row, summing their
/// HP and per-participant damage. New fights already aggregate such adds into
/// one summary row at write time; this makes historical runs -- recorded before
/// the add was aggregated -- display the same way. Non-aux phases and
/// single-instance aux phases are left untouched; first-appearance order holds.
fn collapse_aux_phases(phases: &[FightRecord]) -> Vec<FightRecord> {
    use std::collections::{HashMap, HashSet};

    let mut counts: HashMap<&'static str, usize> = HashMap::new();
    for p in phases {
        if let Some(aux) = crate::assets::aux_target_for_type(p.boss_object_type) {
            *counts.entry(aux.category).or_default() += 1;
        }
    }

    let mut emitted: HashSet<&'static str> = HashSet::new();
    let mut out: Vec<FightRecord> = Vec::with_capacity(phases.len());
    for p in phases {
        let Some(aux) = crate::assets::aux_target_for_type(p.boss_object_type) else {
            out.push(p.clone());
            continue;
        };
        if counts.get(aux.category).copied().unwrap_or(0) <= 1 {
            out.push(p.clone());
            continue;
        }
        if !emitted.insert(aux.category) {
            continue; // this category's merged row was already emitted
        }
        let group: Vec<FightRecord> = phases
            .iter()
            .filter(|q| {
                crate::assets::aux_target_for_type(q.boss_object_type)
                    .is_some_and(|a| a.category == aux.category)
            })
            .cloned()
            .collect();
        let started_at = group
            .iter()
            .map(|g| g.started_at)
            .min()
            .unwrap_or(p.started_at);
        let ended_at = group.iter().map(|g| g.ended_at).max().unwrap_or(p.ended_at);
        let sum_hp = |f: &dyn Fn(&FightRecord) -> i32| {
            group
                .iter()
                .map(|g| f(g) as i64)
                .sum::<i64>()
                .min(i32::MAX as i64) as i32
        };
        out.push(FightRecord {
            id: p.id,
            started_at,
            ended_at,
            dungeon: p.dungeon.clone(),
            dungeon_entered_at: group
                .iter()
                .filter_map(|g| g.dungeon_entered_at)
                .min()
                .or(p.dungeon_entered_at),
            dungeon_modifiers: p.dungeon_modifiers.clone(),
            map_seed: p.map_seed,
            boss_object_type: aux.repr_type,
            boss_name: aux.display_name.to_string(),
            boss_max_hp: sum_hp(&|g| g.boss_max_hp),
            boss_start_hp: sum_hp(&|g| g.boss_start_hp),
            local_object_id: p.local_object_id,
            local_char_id: p.local_char_id,
            killed: group.iter().any(|g| g.killed),
            local_close_calls: group.iter().map(|g| g.local_close_calls).sum(),
            aux_member_count: if crate::assets::aux_category_hides_count(aux.category) {
                None
            } else {
                Some(group.iter().map(|g| g.aux_member_count.unwrap_or(0)).sum())
            },
            spirits: group.iter().map(|g| g.spirits).sum(),
            leisurely: group.iter().any(|g| g.leisurely),
            petless: group.iter().any(|g| g.petless),
            spectral_hm: group.iter().any(|g| g.spectral_hm),
            shatters_hm: group.iter().any(|g| g.shatters_hm),
            participants: aggregate_roster(&group),
            boss_uptime_ms: group.iter().map(|g| g.boss_uptime_ms).sum(),
            boosts: merge_boost_windows(started_at, &group),
            abilities: merge_ability_activations(started_at, &group),
        });
    }
    out
}

/// Fold duplicate phases of a dedup-prone boss (Prismimic mirror halves, a
/// Moonlight Village invulnerable-finish dancer/Umi) that share the same
/// `(boss_object_type, boss_name)` within one encounter run into a single row.
/// The combat tracker keys fights by live object id, so such a boss -- the game
/// re-spawns it as a fresh object or re-detects it while it lingers invulnerable
/// -- yields several records for one boss. Keying on the
/// name too preserves intentional same-type splits such as "First/Second
/// Coming", whose names differ by suffix. Genuinely multi-instance bosses
/// (Pentaract towers, Nest hornets) are not dedup-prone, so they stay separate.
/// First-appearance order holds; HP takes the group max (one boss, not a sum)
/// while damage rosters are aggregated. Applied after [`collapse_aux_phases`].
fn collapse_duplicate_boss_phases(phases: &[FightRecord]) -> Vec<FightRecord> {
    use std::collections::{HashMap, HashSet};

    let key = |p: &FightRecord| (p.boss_object_type, p.boss_name.clone());
    let mut counts: HashMap<(i32, String), usize> = HashMap::new();
    for p in phases {
        if crate::assets::is_dedup_prone_boss(p.boss_object_type) {
            *counts.entry(key(p)).or_default() += 1;
        }
    }

    let mut emitted: HashSet<(i32, String)> = HashSet::new();
    let mut out: Vec<FightRecord> = Vec::with_capacity(phases.len());
    for p in phases {
        if !crate::assets::is_dedup_prone_boss(p.boss_object_type) {
            out.push(p.clone());
            continue;
        }
        let k = key(p);
        if counts.get(&k).copied().unwrap_or(0) <= 1 {
            out.push(p.clone());
            continue;
        }
        if !emitted.insert(k.clone()) {
            continue; // this boss's merged row was already emitted
        }
        let group: Vec<FightRecord> = phases.iter().filter(|q| key(q) == k).cloned().collect();
        let started_at = group
            .iter()
            .map(|g| g.started_at)
            .min()
            .unwrap_or(p.started_at);
        let ended_at = group.iter().map(|g| g.ended_at).max().unwrap_or(p.ended_at);
        out.push(FightRecord {
            id: p.id,
            started_at,
            ended_at,
            dungeon: p.dungeon.clone(),
            dungeon_entered_at: group
                .iter()
                .filter_map(|g| g.dungeon_entered_at)
                .min()
                .or(p.dungeon_entered_at),
            dungeon_modifiers: p.dungeon_modifiers.clone(),
            map_seed: p.map_seed,
            boss_object_type: p.boss_object_type,
            boss_name: p.boss_name.clone(),
            boss_max_hp: group
                .iter()
                .map(|g| g.boss_max_hp)
                .max()
                .unwrap_or(p.boss_max_hp),
            boss_start_hp: group
                .iter()
                .map(|g| g.boss_start_hp)
                .max()
                .unwrap_or(p.boss_start_hp),
            local_object_id: p.local_object_id,
            local_char_id: p.local_char_id,
            killed: group.iter().any(|g| g.killed),
            local_close_calls: group.iter().map(|g| g.local_close_calls).sum(),
            aux_member_count: p.aux_member_count,
            spirits: group.iter().map(|g| g.spirits).sum(),
            leisurely: group.iter().any(|g| g.leisurely),
            petless: group.iter().any(|g| g.petless),
            spectral_hm: group.iter().any(|g| g.spectral_hm),
            shatters_hm: group.iter().any(|g| g.shatters_hm),
            participants: aggregate_roster(&group),
            boss_uptime_ms: group.iter().map(|g| g.boss_uptime_ms).sum(),
            boosts: merge_boost_windows(started_at, &group),
            abilities: merge_ability_activations(started_at, &group),
        });
    }
    out
}

/// Encounter-participant identity matching [`aggregate_roster`]: the local player
/// collapses to one key; remotes key by `(object_id, name)`.
fn participant_key(p: &ParticipantRecord) -> (bool, i32, String) {
    if p.is_local {
        (true, 0, String::new())
    } else {
        (false, p.object_id, p.name.clone())
    }
}

/// End-status of each participant in the encounter's anchor (main boss) phase,
/// combined across rows if the anchor spans several fights. Empty when there is
/// no resolved anchor, or when the anchor is itself an aux damage-summary row
/// (an all-aux encounter): trusting a late-finalizing aux phase could downgrade a
/// genuinely-present player, so callers fall back to the aggregated roster.
fn anchor_end_statuses(
    phases: &[FightRecord],
    anchor_object_type: i32,
) -> std::collections::HashMap<(bool, i32, String), ParticipantEndStatus> {
    let mut map = std::collections::HashMap::new();
    if anchor_object_type == 0 || crate::assets::aux_target_for_type(anchor_object_type).is_some() {
        return map;
    }
    for phase in phases
        .iter()
        .filter(|p| p.boss_object_type == anchor_object_type)
    {
        for p in &phase.participants {
            map.entry(participant_key(p))
                .and_modify(|s| *s = combine_end_status(*s, p.end_status))
                .or_insert(p.end_status);
        }
    }
    map
}

/// Correct spurious per-phase `Nexused` flags on **concurrent aux/side phases**
/// so they reflect the main boss's real fate. Side phases such as
/// the O3 "Messengers" finalize by timeout ~15s after the boss dies, by which
/// point still-present players have teleported/dispersed and are wrongly flagged
/// Nexused. For an aux participant flagged Nexused we adopt the anchor (main
/// boss) fate when the anchor recorded them.
///
/// This is deliberately narrow:
/// - Only aux phases are touched. Sequential real-boss/miniboss phases (e.g. a
///   Chancellor Dammah fought before Oryx) keep their own per-phase fate, so a
///   player who completed the miniboss and only later nexused/died at the boss
///   still reads Present for the miniboss.
/// - Only a raw `Nexused` is ever rewritten; a genuine Present/Died is never
///   downgraded. Participants absent from the anchor keep their raw status.
fn unify_phase_end_statuses(
    phases: &mut [FightRecord],
    anchor_statuses: &std::collections::HashMap<(bool, i32, String), ParticipantEndStatus>,
) {
    for phase in phases.iter_mut() {
        if crate::assets::aux_target_for_type(phase.boss_object_type).is_none() {
            continue;
        }
        for p in phase.participants.iter_mut() {
            if !matches!(p.end_status, ParticipantEndStatus::Nexused) {
                continue;
            }
            if let Some(status) = anchor_statuses.get(&participant_key(p)).copied() {
                p.end_status = status;
            }
        }
    }
}

/// Propagate a participant's death from a concurrent **aux / add-on** phase up
/// into the encounter's other phases (notably the main boss). A player who dies
/// while an add-on is up -- e.g. during a Nest boss's invulnerable Blue Killer
/// Bee Nest / Red Beehemoth add phase -- leaves the main boss's range
/// with no gravestone correlated to the boss fight, so the boss phase records
/// them as `Nexused`. Their death IS captured on the concurrent aux phase, so
/// once a `Died` is seen on an aux phase we mark that player `Died` on every
/// phase that overlaps that aux phase in wall-clock.
///
/// Scope is deliberately aux-*sourced* and wall-clock-scoped: a death at a
/// sequential real boss (e.g. Oryx fought after a completed Treasurer Gemsbok
/// or Chancellor Dammah) must never bleed backward into an earlier boss the
/// player actually cleared alive, even when the death was first seen on an
/// add-on phase belonging to that later fight.
fn propagate_aux_deaths(phases: &mut [FightRecord]) {
    use std::collections::HashMap;
    const OVERLAP_GRACE_MS: i64 = 1_000;

    // Keep the aux phase's active window with each death: a later aux phase must
    // not rewrite the status of an earlier sequential boss that never overlapped
    // it.
    let mut deaths: HashMap<(bool, i32, String), Vec<(ParticipantEndStatus, i64, i64)>> =
        HashMap::new();
    for phase in phases.iter() {
        if crate::assets::aux_target_for_type(phase.boss_object_type).is_none() {
            continue;
        }
        for p in &phase.participants {
            if matches!(p.end_status, ParticipantEndStatus::Died { .. }) {
                let entries = deaths.entry(participant_key(p)).or_default();
                if let Some(existing) = entries.iter_mut().find(|(_, started, ended)| {
                    *started == phase.started_at && *ended == phase.ended_at
                }) {
                    existing.0 = combine_end_status(existing.0, p.end_status);
                } else {
                    entries.push((p.end_status, phase.started_at, phase.ended_at));
                }
            }
        }
    }
    if deaths.is_empty() {
        return;
    }
    for phase in phases.iter_mut() {
        for p in phase.participants.iter_mut() {
            if matches!(p.end_status, ParticipantEndStatus::Died { .. }) {
                continue;
            }
            let Some(entries) = deaths.get(&participant_key(p)) else {
                continue;
            };
            for &(status, aux_started, aux_ended) in entries {
                if phase.started_at <= aux_ended + OVERLAP_GRACE_MS
                    && phase.ended_at >= aux_started - OVERLAP_GRACE_MS
                {
                    p.end_status = combine_end_status(p.end_status, status);
                }
            }
        }
    }
}

/// Convenience: build participant records straight from engine participants.
impl From<&FightParticipant> for ParticipantRecord {
    fn from(p: &FightParticipant) -> Self {
        ParticipantRecord {
            object_id: p.object_id,
            object_type: p.object_type,
            skin_id: p.skin_id,
            tex1: p.tex1,
            tex2: p.tex2,
            name: p.name.clone(),
            equipment: p.equipment,
            equipment_enchants: p.equipment_enchants.clone(),
            damage: p.damage,
            hits: p.hits as i64,
            is_local: p.is_local,
            provenance: p.provenance,
            end_status: p.end_status,
            pet: p.pet.clone(),
            damage_taken: p.damage_taken,
            damage_taken_provenance: p.damage_taken_provenance,
            damage_blocked: p.damage_blocked,
            damage_taken_hits: p.damage_taken_hits.map(|h| h as i64),
            guarded_damage: p.guarded_damage,
            guarded_hits: p.guarded_hits.map(|h| h as i64),
            summon_damage: p.summon_damage,
            summon_hits: p.summon_hits as i64,
            summons: p.summons.clone(),
            weapons: p.weapons.clone(),
            packet_damage: p.packet_damage,
            packet_hits: p.packet_hits,
        }
    }
}

/// A minimal phase view used by the encounter anchor/headline helpers:
/// `(object_type, max_hp, start_hp, killed, ended_at)`.
type PhaseStat = (i32, i32, i32, bool, i64);

fn secret_stat_boss(dungeon: &str, boss: i32, name: &str, killed: bool) -> Option<i32> {
    (killed
        && crate::assets::boss_group(dungeon, boss, name)
            == Some(crate::assets::BossGroup::Exaltation)
        && crate::assets::boss_earns_secret_stats(dungeon, boss))
    .then_some(boss)
}

fn encounter_card_anchor(
    phases: &[PhaseStat],
    last_dancer: Option<i32>,
    stored_killed: bool,
) -> (i32, i32, i32, bool) {
    let (boss, max_hp, start_hp, killed) = last_dancer
        .and_then(|dancer| {
            phases
                .iter()
                .filter(|p| p.0 == dancer)
                .max_by_key(|p| p.4)
                .copied()
        })
        .map(|p| {
            let enc_id = phases
                .iter()
                .find_map(|q| crate::assets::encounter_for_boss_type(q.0))
                .map(|e| e.id);
            (p.0, p.1, p.2, run_killed(enc_id, phases, p.3))
        })
        .unwrap_or_else(|| pick_anchor(phases).unwrap_or((0, 0, 0, false)));
    // Only loot-completable encounters may override an escaped anchor with the
    // stored run flag. MV completion belongs to the dancers, not optional Umi.
    let loot_completable = phases
        .iter()
        .find_map(|p| crate::assets::encounter_for_boss_type(p.0))
        .is_some_and(|e| crate::assets::encounter_supports_loot_completion(e.id));
    let killed = killed
        || (loot_completable && stored_killed)
        || mv_dancers_cleared(phases.iter().map(|p| (p.0, p.3)));
    (boss, max_hp, start_hp, killed)
}

fn encounter_card_name(
    dungeon: &str,
    boss: i32,
    phases: &[(i32, i64, &str)],
    variants: &HashMap<i32, i32>,
) -> String {
    let types: Vec<i32> = phases.iter().map(|p| p.0).collect();
    if let Some(headline) = realm_headline(dungeon, &types) {
        display_boss_name(display_variant_of(variants, boss), headline)
    } else if phases.len() > 1 {
        dungeon.to_string()
    } else {
        phases
            .iter()
            .max_by_key(|p| p.1)
            .map(|p| display_boss_name(display_variant_of(variants, p.0), p.2))
            .unwrap_or_else(|| dungeon.to_string())
    }
}

/// Resolve whether a grouped run counts as killed. Encounters listed in
/// `encounter_completion_all` are killed only when EVERY listed member was killed
/// (e.g. the Tomb of the Ancients' three main bosses); those in
/// `encounter_completion_any` are killed when ANY of their listed members was
/// killed (e.g. a Killer Bee Nest Beehemoth, a Pentaract Tower); everything else
/// defers to the anchor phase's own killed flag.
fn run_killed(enc_id: Option<&str>, phases: &[PhaseStat], anchor_killed: bool) -> bool {
    if let Some(types) = enc_id.and_then(crate::assets::encounter_completion_all) {
        return types
            .iter()
            .all(|t| phases.iter().any(|p| p.0 == *t && p.3));
    }
    match enc_id.and_then(crate::assets::encounter_completion_any) {
        Some(types) => phases.iter().any(|p| p.3 && types.contains(&p.0)),
        None => anchor_killed,
    }
}

/// Whether a Shatters run played in hard mode, which only holds when every main
/// boss the run fought was a hard-mode variant. The Idol and The Source phases
/// are objects hard mode unlocks, not bosses it renames, so they are ignored: a
/// group that destroyed the Stone Idol (Valen) but never The Source fights a
/// hard-mode first boss and a regular second one, and the card stays regular. A
/// run escaped before reaching the next boss still counts while every boss
/// fought until then was hard mode.
fn shatters_run_is_hard_mode(phases: impl IntoIterator<Item = (i32, bool)>) -> bool {
    let mut main_bosses = phases
        .into_iter()
        .filter(|(object_type, _)| crate::assets::is_shatters_main_boss(*object_type));
    main_bosses.next().is_some_and(|(_, hm)| hm) && main_bosses.all(|(_, hm)| hm)
}

/// Whether a Moonlight Village run defeated every dancer. The dungeon is
/// cleared by the three dancers alone; Kitsune Umi is an optional secret boss
/// fought after them, so a run that escaped (or never found) her is still a
/// clear. The dancers go invulnerable instead of dying on a partial run, so a
/// dance abandoned midway stays Escaped.
fn mv_dancers_cleared(phases: impl IntoIterator<Item = (i32, bool)>) -> bool {
    let defeated: Vec<i32> = phases
        .into_iter()
        .filter(|(object_type, killed)| {
            *killed && crate::assets::MV_DANCER_TYPES.contains(object_type)
        })
        .map(|(object_type, _)| object_type)
        .collect();
    crate::assets::MV_DANCER_TYPES
        .iter()
        .all(|t| defeated.contains(t))
}

/// Moonlight Village's main boss: the dancer the party was recording damage on
/// last, as an object type.
///
/// Only one boss records damage at a time, so the last dancer to start a fight
/// is the one the dance ended on -- the boss the run's loot and clear belong to,
/// and the one whose row headlines the card. Finalization order can't be used:
/// a suspended/re-detected earlier dancer can flush after the final one.
/// Kitsune Umi is optional and never the main boss; runs without a dancer return
/// `None` and fall through to the generic anchor rules.
fn mv_dancer_main(phases: impl Iterator<Item = (i32, i64)>) -> Option<i32> {
    phases
        .filter(|(object_type, _)| crate::assets::MV_DANCER_TYPES.contains(object_type))
        .max_by_key(|(_, started_at)| *started_at)
        .map(|(object_type, _)| object_type)
}

/// Pick the anchor phase for a grouped run: the encounter's declared
/// `anchor_type` when present, else the latest-ended real (non-aux) boss (tie:
/// higher max HP), else any aux row. Returns `(object_type, max_hp, start_hp,
/// killed)` with `killed` resolved via [`run_killed`].
fn pick_anchor(phases: &[PhaseStat]) -> Option<(i32, i32, i32, bool)> {
    if phases.is_empty() {
        return None;
    }
    let enc = phases
        .iter()
        .find_map(|p| crate::assets::encounter_for_boss_type(p.0));
    let enc_id = enc.map(|e| e.id);
    // Only honor the declared anchor when every *real* boss phase belongs to the
    // same encounter. Aux damage-summary rows and treasure crates don't count as
    // separate bosses. A dungeon instance that also killed a standalone boss
    // outside the encounter (e.g. Forax's curated "Waste" miniboss alongside the
    // final boss Acidus) must instead fall through to the latest-ended boss so
    // the card headlines on the real final boss rather than the miniboss.
    let single_encounter = enc_id.is_some_and(|id| {
        phases.iter().all(|p| {
            if crate::assets::aux_target_for_type(p.0).is_some()
                || crate::assets::is_treasure_crate_type(p.0)
                || crate::assets::is_post_boss_bonus_type(p.0)
                || crate::assets::is_optional_secondary_boss_type(p.0)
            {
                return true;
            }
            crate::assets::encounter_for_boss_type(p.0).is_some_and(|e| e.id == id)
        })
    });
    if let Some(enc) = enc.filter(|_| single_encounter) {
        if let Some(p) = phases
            .iter()
            .filter(|p| p.0 == enc.anchor_type)
            .max_by(|a, b| a.4.cmp(&b.4))
        {
            return Some((p.0, p.1, p.2, run_killed(enc_id, phases, p.3)));
        }
    }
    // Anchor priority tiers: a real boss (3) outranks a Prismimic / optional
    // secondary boss (2) -- which follows or accompanies the real boss, so it
    // must not headline the run -- which outranks a treasure crate (1), which
    // outranks an aux damage-summary add (0). This keeps the dungeon card
    // headlined by its actual boss even when a loot crate was opened or a
    // Prismimic / side boss appeared (and thus "ended") after the boss died.
    // Within the top tier, pick the latest-ended row (tie: higher max HP).
    fn anchor_tier(otype: i32) -> u8 {
        if crate::assets::aux_target_for_type(otype).is_some() {
            0
        } else if crate::assets::is_treasure_crate_type(otype) {
            1
        } else if crate::assets::is_post_boss_bonus_type(otype)
            || crate::assets::is_optional_secondary_boss_type(otype)
        {
            2
        } else {
            3
        }
    }
    let top_tier = phases.iter().map(|p| anchor_tier(p.0)).max().unwrap_or(0);
    let best = phases
        .iter()
        .filter(|p| anchor_tier(p.0) == top_tier)
        .max_by(|a, b| a.4.cmp(&b.4).then(a.1.cmp(&b.1)))?;
    Some((best.0, best.1, best.2, run_killed(enc_id, phases, best.3)))
}

/// The display variant of `object_type`'s encounter per a [`CombatDatabase`]
/// `display_variants` lookup, falling back to `object_type` itself for an
/// encounter with no reskin (or none recorded yet).
fn display_variant_of(variants: &HashMap<i32, i32>, object_type: i32) -> i32 {
    variants
        .get(&crate::assets::encounter_canonical_type(object_type))
        .copied()
        .unwrap_or(object_type)
}

/// Display name for a boss phase: restores the Prismimic Attacker/Defender
/// distinction (both share the game DisplayId "Prismimic") so the two mirror
/// rows read clearly; every other boss keeps its stored name.
fn display_boss_name(object_type: i32, stored: &str) -> String {
    // A seasonally-reskinned encounter is named by its *current* asset name (the
    // reskin's name while the season is live, the base name otherwise), so every
    // card for the encounter reads uniformly regardless of when it was recorded.
    if crate::assets::encounter_variant_types(object_type).len() > 1 {
        if let Some(name) = crate::assets::get_asset_manager().object_name(object_type) {
            return name;
        }
    }
    crate::assets::prismimic_display_name(object_type)
        .map(str::to_string)
        .unwrap_or_else(|| stored.to_string())
}

/// Strip the Marble Colossus survival-phase suffix so the summary list card and
/// the boss search suggestion/chip show a single unified "Marble Colossus". The
/// suffix is retained in the per-phase DPS breakdown (player roster view).
pub(crate) fn strip_boss_phase_suffix(name: &str) -> &str {
    name.strip_suffix(" (Pre-survival)")
        .or_else(|| name.strip_suffix(" (Post-survival)"))
        .unwrap_or(name)
}

/// Canonical headline for a realm-grouped encounter that occurs outside a
/// groupable dungeon (i.e. in the open Realm). Returns the encounter's display
/// name so the card is titled by the boss instead of the map name ("Realm").
/// Dungeon runs return `None` and keep their dungeon headline.
fn realm_headline(dungeon: &str, object_types: &[i32]) -> Option<&'static str> {
    if super::tracker::is_groupable_dungeon(dungeon) {
        return None;
    }
    let enc = object_types
        .iter()
        .find_map(|&t| crate::assets::encounter_for_boss_type(t))?;
    crate::assets::encounter_realm_grouped(enc.id).then_some(enc.display_name)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::combat::types::{
        CompletedFight, DamageProvenance, FightParticipant, ParticipantEndStatus,
    };

    #[test]
    fn ability_form_skin_round_trips_and_old_rows_default_to_normal() {
        let activation = AbilityActivation {
            item_id: 0x7b73,
            enchants: vec![1, 2],
            start_offset_ms: 1_000,
            window_ms: 2_000,
            damage: 555,
            hits: 3,
            form_skin: Some(0x7b17),
        };
        let encoded = serialize_abilities(std::slice::from_ref(&activation)).expect("encoded");
        let parsed = parse_abilities(Some(&encoded));
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].form_skin, Some(0x7b17));
        assert_eq!(parsed[0].damage, 555);
        assert_eq!(parsed[0].enchants, vec![1, 2]);

        // Records written before forms were tracked have six fields.
        let old = parse_abilities(Some("1000,2000,31603,555,3,1:2"));
        assert_eq!(old.len(), 1);
        assert_eq!(old[0].form_skin, None);
        assert_eq!(old[0].damage, 555);
    }

    #[test]
    fn legacy_combat_repairs_are_deferred_bounded_atomic_and_resumable() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("combat.db");
        let mut db = CombatDatabase::open_writer(&path).unwrap();
        for n in 0..70 {
            let mut fight = sample_fight();
            fight.boss_object_type = crate::assets::SHATTERS_QUEEN_TYPE;
            fight.boss_name = "Shatters A22".into();
            fight.started_at = n * 1000;
            fight.ended_at = n * 1000 + 500;
            db.insert_fight(&fight).unwrap();
        }
        db.conn.execute_batch("PRAGMA user_version=53").unwrap();
        db.initialize(None).unwrap();
        let renamed = |db: &CombatDatabase| -> i64 {
            db.conn
                .query_row(
                    "SELECT COUNT(*) FROM fights WHERE boss_name='The Shattered Queen'",
                    [],
                    |r| r.get(0),
                )
                .unwrap()
        };
        assert_eq!(renamed(&db), 0, "schema upgrades must not repair history");
        db.conn.execute_batch(
            "CREATE TRIGGER fail_legacy BEFORE UPDATE ON fights BEGIN SELECT RAISE(FAIL,'test repair failure'); END;"
        ).unwrap();
        assert!(db.historical_repair_batch(None).is_err());
        assert_eq!(renamed(&db), 0);
        assert_eq!(db.conn.query_row(
            "SELECT cursor FROM historical_repairs WHERE repair_id='legacy-combat-054-label'",
            [], |r|r.get::<_,i64>(0),
        ).unwrap(),0);
        db.conn.execute_batch("DROP TRIGGER fail_legacy").unwrap();
        db.historical_repair_batch(None).unwrap();
        assert_eq!(renamed(&db), 64);
        let mut late = sample_fight();
        late.boss_object_type = crate::assets::SHATTERS_QUEEN_TYPE;
        late.boss_name = "Shatters A22".into();
        db.insert_fight(&late).unwrap();
        drop(db);
        let mut db = CombatDatabase::open_writer(&path).unwrap();
        finish_recurring_repairs(&mut db, None);
        assert_eq!(
            renamed(&db),
            70,
            "late writes are outside the migration cutoff"
        );
        finish_recurring_repairs(&mut db, None);
        assert_eq!(renamed(&db), 70);
    }

    #[test]
    fn legacy_combat_repairs_match_the_previous_migration_results() {
        let mut db = CombatDatabase::open_in_memory().unwrap();
        let mut reference = CombatDatabase::open_in_memory().unwrap();
        for n in 0..70 {
            let mut fight = escaped_fight("Snake Pit", 123, 7);
            fight.local_char_id = 1;
            fight.started_at = n * 1000;
            fight.ended_at = n * 1000 + 500;
            if n == 0 || n == 64 {
                fight.encounter_id = Some("dungeon_run".into());
                fight.encounter_run_id = Some(format!("live-{n}"));
            }
            db.insert_fight(&fight).unwrap();
            reference.insert_fight(&fight).unwrap();
        }
        reference.migrate_legacy_reference(4).unwrap();
        finish_recurring_repairs(&mut reference, None);
        db.migrate(4).unwrap();
        finish_recurring_repairs(&mut db, None);
        let headers = |db: &CombatDatabase| {
            db.conn.prepare(
                "SELECT id,encounter_id,encounter_run_id,dungeon,boss_name,boss_group FROM fights ORDER BY id"
            ).unwrap().query_map([],|r|Ok((
                r.get::<_,i64>(0)?,r.get::<_,Option<String>>(1)?,r.get::<_,Option<String>>(2)?,
                r.get::<_,String>(3)?,r.get::<_,String>(4)?,r.get::<_,Option<String>>(5)?,
            ))).unwrap().collect::<SqlResult<Vec<_>>>().unwrap()
        };
        assert_eq!(headers(&db), headers(&reference));
        let totals = |db: &CombatDatabase| {
            db.dungeon_time_totals()
                .unwrap()
                .into_iter()
                .map(|r| (r.dungeon, r.total_time_ms, r.completions))
                .collect::<Vec<_>>()
        };
        assert_eq!(totals(&db), totals(&reference));
    }

    #[test]
    fn regrouping_retires_old_awards_but_history_deletion_keeps_them() {
        let mut db = CombatDatabase::open_in_memory().unwrap();
        for n in 0..2 {
            let mut fight = flawless_fight(
                "Fungal Cavern",
                45712,
                vec![secret_local_part(80_000, ParticipantEndStatus::Present)],
            );
            fight.local_char_id = 1;
            fight.map_seed = 7;
            fight.started_at = n * 1000;
            fight.ended_at = n * 1000 + 500;
            db.insert_fight(&fight).unwrap();
        }
        assert_eq!(db.reconcile_stat_awards().unwrap().get(&1).unwrap().0, 2);
        db.migrate(19).unwrap();
        finish_recurring_repairs(&mut db, None);
        let totals = db.persisted_combat_totals(&[1]).unwrap();
        assert_eq!(totals.stat_awards.get(&1).unwrap().0, 1);
        db.clear_all().unwrap();
        finish_recurring_repairs(&mut db, None);
        assert_eq!(
            db.persisted_combat_totals(&[1]).unwrap().stat_awards,
            totals.stat_awards
        );
    }

    #[test]
    fn legacy_repair_registration_survives_schema_failure_without_moving_cutoffs() {
        let mut db = CombatDatabase::open_in_memory().unwrap();
        db.insert_fight(&sample_fight()).unwrap();
        db.conn
            .execute_batch(
                "DROP INDEX idx_fights_loot_link;
             CREATE TABLE idx_fights_loot_link(blocker INTEGER);
             PRAGMA user_version=53;",
            )
            .unwrap();
        assert!(db.migrate(53).is_err());
        assert_eq!(
            db.conn
                .query_row("PRAGMA user_version", [], |r| r.get::<_, i32>(0))
                .unwrap(),
            53
        );
        let cutoff = |db: &CombatDatabase| {
            db.conn.query_row(
            "SELECT cutoff FROM historical_repairs WHERE repair_id='legacy-combat-054-label'",
            [],|r|r.get::<_,i64>(0),
        ).unwrap()
        };
        assert_eq!(cutoff(&db), 1);
        db.insert_fight(&sample_fight()).unwrap();
        db.conn
            .execute_batch("DROP TABLE idx_fights_loot_link")
            .unwrap();
        db.migrate(53).unwrap();
        assert_eq!(
            cutoff(&db),
            1,
            "replaying schema work cannot expand registered repairs"
        );
    }

    #[test]
    fn legacy_run_cutoff_rejects_a_new_orphan_even_when_sqlite_reuses_its_rowid() {
        let mut db = CombatDatabase::open_in_memory().unwrap();
        let mut old = sample_fight();
        old.encounter_id = Some("dungeon_run".into());
        old.encounter_run_id = Some("old-run".into());
        db.insert_fight(&old).unwrap();
        db.conn
            .execute("UPDATE encounter_runs SET live_origin=0", [])
            .unwrap();
        let old_rowid: i64 = db
            .conn
            .query_row("SELECT rowid FROM encounter_runs", [], |r| r.get(0))
            .unwrap();
        db.migrate(42).unwrap();
        db.conn
            .execute_batch(
                "DELETE FROM fight_participants; DELETE FROM fights; DELETE FROM encounter_runs;",
            )
            .unwrap();
        old.encounter_run_id = Some("new-live-run".into());
        db.insert_fight(&old).unwrap();
        assert_eq!(
            db.conn
                .query_row("SELECT rowid FROM encounter_runs", [], |r| r
                    .get::<_, i64>(0),)
                .unwrap(),
            old_rowid
        );
        db.conn
            .execute_batch("DELETE FROM fight_participants; DELETE FROM fights;")
            .unwrap();
        finish_recurring_repairs(&mut db, None);
        assert!(db.dungeon_time_totals().unwrap().is_empty());
        assert_eq!(
            db.conn
                .query_row("SELECT run_id FROM encounter_runs", [], |r| r
                    .get::<_, String>(0),)
                .unwrap(),
            "new-live-run",
            "legacy pruning cannot delete a newly orphaned live run"
        );
    }

    #[test]
    fn legacy_time_seed_precedes_later_purges_and_preserves_live_totals() {
        let mut db = CombatDatabase::open_in_memory().unwrap();
        let mut old = sample_fight();
        old.dungeon = "Legacy The Shatters".into();
        old.boss_object_type = 52513;
        old.encounter_id = Some("dungeon_run".into());
        old.encounter_run_id = Some("old-run".into());
        old.started_at = 1000;
        old.ended_at = 6000;
        old.killed = true;
        db.insert_fight(&old).unwrap();
        db.migrate(42).unwrap();
        db.add_dungeon_time("Legacy The Shatters", 10_000, true)
            .unwrap();
        let mut live = old.clone();
        live.boss_object_type = 52560;
        live.encounter_run_id = Some("live-run".into());
        live.started_at = 10_000;
        live.ended_at = 20_000;
        let live_id = db.insert_fight(&live).unwrap();
        finish_recurring_repairs(&mut db, None);
        let total = db
            .dungeon_time_totals()
            .unwrap()
            .into_iter()
            .find(|r| r.dungeon == "Legacy The Shatters")
            .unwrap();
        assert_eq!(total.total_time_ms, 15_000);
        assert_eq!(total.completions, 2);
        assert_eq!(
            db.conn
                .query_row("SELECT COUNT(*) FROM fights", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            1
        );
        assert_eq!(
            db.conn
                .query_row("SELECT id FROM fights", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            live_id
        );
        finish_recurring_repairs(&mut db, None);
        assert_eq!(
            db.dungeon_time_totals()
                .unwrap()
                .into_iter()
                .find(|r| r.dungeon == "Legacy The Shatters")
                .unwrap()
                .total_time_ms,
            15_000
        );
    }

    struct RepairTestAssets {
        directory: tempfile::TempDir,
        previous_directory: Option<std::path::PathBuf>,
    }

    impl RepairTestAssets {
        fn load_if_needed() -> Option<Self> {
            let manager = crate::assets::get_asset_manager();
            if manager.is_loaded() {
                return None;
            }
            let fixture = Self {
                directory: tempfile::tempdir().unwrap(),
                previous_directory: manager.assets_dir(),
            };
            std::fs::write(
                fixture.directory.path().join("ObjectID.list"),
                concat!(
                    "100;The Forgotten King;Character;;;;ENEMY,BOSS;The Forgotten King\n",
                    "45712;Crystal Worm Mother;Character;;;;ENEMY,BOSS;Crystal Worm Mother\n",
                    "20789;MV Fishing Loot 1;Character;;;;ENEMY;MV Fishing Loot 1\n",
                ),
            )
            .unwrap();
            manager.set_assets_dir(fixture.directory.path());
            assert!(manager.try_load(), "{:?}", manager.last_error());
            Some(fixture)
        }
    }

    impl Drop for RepairTestAssets {
        fn drop(&mut self) {
            crate::assets::get_asset_manager().set_assets_dir(
                self.previous_directory
                    .clone()
                    .unwrap_or_else(|| self.directory.path().join("unloaded")),
            );
        }
    }

    fn finish_recurring_repairs(db: &mut CombatDatabase, loot_path: Option<&Path>) {
        let temp = tempfile::tempdir().unwrap();
        let empty_loot = temp.path().join("loot.db");
        let _loot = crate::loot::LootDatabase::open_writer(&empty_loot, None).unwrap();
        let path = loot_path.unwrap_or(&empty_loot);
        let _ = a_boss_mark_id();
        let _assets = RepairTestAssets::load_if_needed();
        for _ in 0..10_000 {
            let batch = db.historical_repair_batch(Some(path)).unwrap();
            if !batch.pending {
                return;
            }
        }
        panic!("recurring repairs failed to finish");
    }

    #[test]
    fn recurring_repairs_resume_with_a_frozen_cutoff_and_keep_run_boundaries() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("combat.db");
        let mut db = CombatDatabase::open_writer(&path).unwrap();
        for n in (0..70).rev() {
            let mut fight = escaped_fight("Snake Pit", 123, 7);
            fight.local_char_id = 1;
            fight.started_at = n * 1000;
            fight.ended_at = n * 1000 + 500;
            db.insert_fight(&fight).unwrap();
        }
        db.historical_repair_batch(None).unwrap();
        let before: (i64, i64) = db.conn.query_row(
            "SELECT cutoff, cursor FROM historical_repairs WHERE repair_id='encounter-grouping-v1'",
            [], |r| Ok((r.get(0)?, r.get(1)?)),
        ).unwrap();
        assert_eq!(before.0, 70);
        let mut late = escaped_fight("Snake Pit", 123, 8);
        late.local_char_id = 1;
        let late_id = db.insert_fight(&late).unwrap();
        drop(db);
        let mut db = CombatDatabase::open_writer(&path).unwrap();
        finish_recurring_repairs(&mut db, None);
        let groups: i64 = db
            .conn
            .query_row(
                "SELECT COUNT(DISTINCT encounter_run_id) FROM fights WHERE id<=70",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(groups, 1, "a run crosses batch and process boundaries");
        let late_group: Option<String> = db
            .conn
            .query_row(
                "SELECT encounter_run_id FROM fights WHERE id=?1",
                [late_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            late_group, None,
            "new history is outside the historical cutoff"
        );
        let checkpoints: Vec<(String, i64, i64)> = db
            .conn
            .prepare(
                "SELECT repair_id, cutoff, cursor FROM historical_repairs
             WHERE repair_id<>'live-loot-proofs-v1' ORDER BY repair_id",
            )
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap()
            .collect::<SqlResult<_>>()
            .unwrap();
        finish_recurring_repairs(&mut db, None);
        let after: Vec<(String, i64, i64)> = db
            .conn
            .prepare(
                "SELECT repair_id, cutoff, cursor FROM historical_repairs
             WHERE repair_id<>'live-loot-proofs-v1' ORDER BY repair_id",
            )
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap()
            .collect::<SqlResult<_>>()
            .unwrap();
        assert_eq!(after, checkpoints, "completed repairs never replay");
    }

    #[test]
    fn recurring_grouping_keeps_the_maximum_run_end_across_batches_and_restart() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("combat.db");
        let mut db = CombatDatabase::open_writer(&path).unwrap();
        let mut reference = CombatDatabase::open_in_memory().unwrap();
        for n in 0..65 {
            let mut fight = escaped_fight("Snake Pit", 123, 7);
            fight.local_char_id = 1;
            fight.started_at = if n == 64 { 2_000_000 } else { n * 1000 };
            fight.ended_at = if n == 0 {
                1_000_000
            } else {
                fight.started_at + 500
            };
            db.insert_fight(&fight).unwrap();
            reference.insert_fight(&fight).unwrap();
        }
        reference.backfill_encounter_runs().unwrap();
        let expected_groups: i64 = reference
            .conn
            .query_row(
                "SELECT COUNT(DISTINCT encounter_run_id) FROM fights",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(expected_groups, 1);
        db.historical_repair_batch(None).unwrap();
        let carried_end: i64 = db
            .conn
            .query_row("SELECT last_ended FROM historical_repair_groups", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(carried_end, 1_000_000);
        drop(db);
        let mut db = CombatDatabase::open_writer(&path).unwrap();
        db.historical_repair_batch(None).unwrap();
        let groups: i64 = db
            .conn
            .query_row(
                "SELECT COUNT(DISTINCT encounter_run_id) FROM fights",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            groups, expected_groups,
            "overlapping phases must not shorten a run"
        );
        let run_end: i64 = db
            .conn
            .query_row("SELECT ended_at FROM encounter_runs", [], |r| r.get(0))
            .unwrap();
        assert_eq!(run_end, 2_000_500);
    }

    #[test]
    fn recurring_repairs_roll_back_changes_and_checkpoints_together() {
        let mut db = CombatDatabase::open_in_memory().unwrap();
        let mut fight = escaped_fight("Snake Pit", 123, 7);
        fight.local_char_id = 1;
        let id = db.insert_fight(&fight).unwrap();
        db.conn
            .execute_batch(
                "CREATE TRIGGER fail_repair BEFORE UPDATE ON fights BEGIN
             SELECT RAISE(FAIL, 'injected repair failure'); END;",
            )
            .unwrap();
        assert!(db.historical_repair_batch(None).is_err());
        assert!(db.conn.is_autocommit());
        for table in [
            "historical_repairs",
            "encounter_runs",
            "historical_repair_groups",
        ] {
            let count: i64 = db
                .conn
                .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0))
                .unwrap();
            assert_eq!(count, 0, "{table} must roll back");
        }
        assert!(db
            .conn
            .query_row(
                "SELECT encounter_run_id IS NULL FROM fights WHERE id=?1",
                [id],
                |r| r.get::<_, bool>(0),
            )
            .unwrap());
        db.conn.execute_batch("DROP TRIGGER fail_repair").unwrap();
        finish_recurring_repairs(&mut db, None);
        assert!(db
            .conn
            .query_row(
                "SELECT encounter_run_id IS NOT NULL FROM fights WHERE id=?1",
                [id],
                |r| r.get::<_, bool>(0),
            )
            .unwrap());
    }

    #[test]
    fn recurring_repairs_yield_immediately_on_writer_contention() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("combat.db");
        let mut db = CombatDatabase::open_writer(&path).unwrap();
        db.insert_fight(&sample_fight()).unwrap();
        let other = Connection::open(&path).unwrap();
        other.execute_batch("BEGIN IMMEDIATE").unwrap();
        let started = std::time::Instant::now();
        let result = db.historical_repair_batch(None);
        let elapsed = started.elapsed();
        other.execute_batch("ROLLBACK").unwrap();
        assert!(result.is_err());
        assert!(elapsed < std::time::Duration::from_secs(1), "{elapsed:?}");
        assert!(db.conn.is_autocommit());
        let timeout: i64 = db
            .conn
            .query_row("PRAGMA busy_timeout", [], |r| r.get(0))
            .unwrap();
        assert_eq!(
            timeout, 5_000,
            "normal persistence retains its busy timeout"
        );
        db.historical_repair_batch(None).unwrap();
    }

    #[test]
    fn recurring_repairs_wait_for_paired_history_without_consuming_completion() {
        let temp = tempfile::tempdir().unwrap();
        let missing = temp.path().join("loot.db");
        let mut db = CombatDatabase::open_in_memory().unwrap();
        let id = db
            .insert_fight(&escaped_fight("Lair of Shaitan", 28058, 7))
            .unwrap();
        for _ in 0..10 {
            db.historical_repair_batch(Some(&missing)).unwrap();
        }
        assert!(!missing.exists());
        let consumed: i64 = db
            .conn
            .query_row(
                "SELECT COUNT(*) FROM historical_repairs WHERE repair_id LIKE '%loot-completion%'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(consumed, 0);
        assert_eq!(killed_flag(&db, id), 0);
        write_loot_db_with_drop(&missing, 7, 28058, 65_000, &[17]);
        finish_recurring_repairs(&mut db, Some(&missing));
        assert_eq!(killed_flag(&db, id), 1);
    }

    #[test]
    fn recurring_repairs_match_previous_grouping_and_completion_rules() {
        let temp = tempfile::tempdir().unwrap();
        let loot = temp.path().join("loot.db");
        write_loot_db_with_drop(&loot, 7, 30034, 65_000, &[]);
        let mut reference = CombatDatabase::open_in_memory().unwrap();
        let mut deferred = CombatDatabase::open_in_memory().unwrap();
        for seed in [0, 7, 8, -9] {
            for (start, char_id) in [(1_000, 1), (10_000, 1), (3_000_000, 1), (1_000, 2)] {
                let mut fight = escaped_by_nexus_fight("Legacy Lair of Draconis", 30019, seed);
                fight.local_char_id = char_id;
                fight.started_at = start;
                fight.ended_at = start + 30_000;
                reference.insert_fight(&fight).unwrap();
                deferred.insert_fight(&fight).unwrap();
            }
        }
        reference.backfill_encounter_runs().unwrap();
        reference
            .complete_legacy_lod_dragons_from_loot(Some(&loot))
            .unwrap();
        reference.complete_bosses_from_loot(Some(&loot)).unwrap();
        reference.backfill_legacy_lod_from_ivory().unwrap();
        reference.repair_local_nexus_on_completed_fights().unwrap();
        finish_recurring_repairs(&mut deferred, Some(&loot));
        for id in 1..=16 {
            let header = |db: &CombatDatabase| {
                db.conn
                    .query_row(
                        "SELECT encounter_run_id, killed FROM fights WHERE id=?1",
                        [id],
                        |r| Ok((r.get::<_, Option<String>>(0)?, r.get::<_, bool>(1)?)),
                    )
                    .unwrap()
            };
            assert_eq!(header(&reference), header(&deferred));
            assert_eq!(
                participant_status(&reference, id, "Me"),
                participant_status(&deferred, id, "Me")
            );
        }
    }

    #[test]
    fn live_loot_recovery_catches_up_without_replaying_a_completed_proof() {
        if a_boss_mark_id().is_none() {
            eprintln!("skipping: game assets not available");
            return;
        }
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("combat.db");
        let loot = temp.path().join("loot.db");
        write_loot_db_with_drop(&loot, 0, 0, 0, &[]);
        let mut db = CombatDatabase::open_writer(&path).unwrap();
        finish_recurring_repairs(&mut db, Some(&loot));
        let now = chrono::Utc::now().timestamp_millis();
        let mut far = escaped_fight("Lair of Shaitan", 28058, 7);
        far.started_at = now - 300_000;
        far.ended_at = now - 200_000;
        let far_id = db.insert_fight(&far).unwrap();
        let mut near = far.clone();
        near.started_at = now - 60_000;
        near.ended_at = now - 1_000;
        let near_id = db.insert_fight(&near).unwrap();
        Connection::open(&loot).unwrap().execute(
            "INSERT INTO loot_drops(id, map_seed, mob_type, timestamp) VALUES (2, 7, 28058, ?1)",
            [now],
        ).unwrap();
        db.historical_repair_batch(Some(&loot)).unwrap();
        assert_eq!(killed_flag(&db, near_id), 1);
        assert_eq!(killed_flag(&db, far_id), 0);
        drop(db);
        let mut db = CombatDatabase::open_writer(&path).unwrap();
        for _ in 0..3 {
            db.historical_repair_batch(Some(&loot)).unwrap();
        }
        assert_eq!(
            killed_flag(&db, far_id),
            0,
            "one bag must not complete another fragment on resume"
        );
        Connection::open(&loot).unwrap().execute(
            "INSERT INTO loot_drops(id, map_seed, mob_type, timestamp) VALUES (3, 8, 28058, ?1)",
            [now],
        ).unwrap();
        db.historical_repair_batch(Some(&loot)).unwrap();
        drop(db);
        let mut db = CombatDatabase::open_writer(&path).unwrap();
        near.map_seed = 8;
        let late_id = db.insert_fight(&near).unwrap();
        db.historical_repair_batch(Some(&loot)).unwrap();
        assert_eq!(
            killed_flag(&db, late_id),
            1,
            "late fight uses durable pending proof"
        );
    }

    #[test]
    fn combat_counter_ledgers_survive_history_deletion_and_cache_replay() {
        let mut db = CombatDatabase::open_in_memory().unwrap();
        let mut fight = flawless_fight(
            "Fungal Cavern",
            45712,
            vec![secret_local_part(80_000, ParticipantEndStatus::Present)],
        );
        fight.local_close_calls = 3;
        let id = db.insert_fight(&fight).unwrap();
        db.reconcile_stat_awards_for_selections(&[FightSelection::Single(id)])
            .unwrap();
        db.delete_selection(&FightSelection::Single(id)).unwrap();
        let batch = db.persisted_combat_totals(&[1, 42]).unwrap();
        assert_eq!(batch.stat_awards[&1], (1, 0, 0));
        assert_eq!(batch.stat_awards[&42], (0, 0, 0));
        assert_eq!(batch.close_calls[&1], 3);
        assert_eq!(db.persisted_combat_totals(&[1]).unwrap().close_calls[&1], 3);
    }

    #[test]
    fn weapon_pattern_breakdown_roundtrips_and_legacy_rows_still_parse() {
        let weapons = vec![WeaponContribution {
            weapon_id: 3073,
            enchants: vec![0x4008],
            damage: 1200,
            hits: 6,
            patterns: vec![PatternContribution {
                projectile_id: 1,
                enchant_id: Some(0x4008),
                damage: 600,
                hits: 3,
            }],
            ls: Vec::new(),
            item_procs: Vec::new(),
        }];
        let stored = serialize_weapons(&weapons).expect("weapons serialize");
        assert_eq!(parse_weapons(Some(&stored)), weapons);

        // Rows written before the pattern breakdown existed end at the enchant
        // list and must still read (with no pattern rows).
        let legacy = parse_weapons(Some("3073,1200,6,16392"));
        assert_eq!(legacy.len(), 1);
        assert_eq!(legacy[0].weapon_id, 3073);
        assert_eq!(legacy[0].enchants, vec![16392]);
        assert!(legacy[0].patterns.is_empty());
    }

    #[test]
    fn combine_end_status_is_died_over_present_over_nexused() {
        use ParticipantEndStatus::*;
        // Present at any phase end beats a nexused flag from another phase
        // (order-independent).
        assert_eq!(combine_end_status(Present, Nexused), Present);
        assert_eq!(combine_end_status(Nexused, Present), Present);
        // A correlated grave (Died) always wins over present/nexused.
        assert_eq!(
            combine_end_status(Present, Died { grave_type: 1830 }),
            Died { grave_type: 1830 }
        );
        assert_eq!(
            combine_end_status(Died { grave_type: 1830 }, Present),
            Died { grave_type: 1830 }
        );
        assert_eq!(
            combine_end_status(Nexused, Died { grave_type: 1837 }),
            Died { grave_type: 1837 }
        );
        // Never present anywhere -> stays nexused.
        assert_eq!(combine_end_status(Nexused, Nexused), Nexused);
    }

    #[test]
    fn reskinned_encounter_history_reads_with_one_display_variant() {
        // A classic Sphinx fight and a "Withered Sphinx" (its seasonal reskin) are
        // the same encounter. The list must label and picture both rows with the
        // variant the player fought most recently -- not each row's own stored id,
        // which is what made one history show two different boss names.
        fn sphinx(object_type: i32, name: &str, started_at: i64) -> CompletedFight {
            let mut fight = sample_fight();
            fight.boss_object_type = object_type;
            fight.boss_name = name.to_string();
            fight.started_at = started_at;
            fight.ended_at = started_at + 10_000;
            fight
        }
        let mut db = CombatDatabase::open_in_memory().unwrap();
        db.insert_fight(&sphinx(3412, "Grand Sphinx", 1_000))
            .unwrap();
        db.insert_fight(&sphinx(22000, "Withered Sphinx", 50_000))
            .unwrap();

        let rows = db
            .standalone_summaries(
                &FightQuery::default(),
                10,
                None,
                &db.display_variants().unwrap(),
            )
            .unwrap();
        assert_eq!(rows.len(), 2);
        // Stored ids are untouched (newest fight first) ...
        assert_eq!(rows[0].boss_object_type, 22000);
        assert_eq!(rows[1].boss_object_type, 3412);
        // ... while both rows share the encounter's one display variant (the most
        // recently fought one). The name and portrait are resolved from that
        // variant, so every row for the encounter reads and draws identically: a
        // classic row can no longer say "Grand Sphinx" beside a reskin row.
        assert_eq!(rows[0].display_object_type, 22000);
        assert_eq!(rows[1].display_object_type, 22000);
    }

    fn sample_fight() -> CompletedFight {
        CompletedFight {
            started_at: 1000,
            ended_at: 61_000,
            dungeon: "Mad Lab".to_string(),
            dungeon_entered_at: None,
            dungeon_modifiers: Vec::new(),
            map_seed: 42,
            boss_object_type: 0x10E4,
            boss_name: "Dr Terrible".to_string(),
            boss_max_hp: 300_000,
            boss_start_hp: 300_000,
            local_object_id: 1000,
            local_char_id: 777,
            killed: true,
            reached_zero: true,
            joined_late: false,
            encounter_id: None,
            encounter_run_id: None,
            local_close_calls: 0,
            aux_member_count: None,
            spirits: 0,
            leisurely: false,
            petless: false,
            spectral_hm: false,
            shatters_hm: false,
            participants: vec![
                FightParticipant {
                    object_id: 600,
                    object_type: 0x0321,
                    skin_id: 5678,
                    tex1: 0x0100_00ff,
                    tex2: 0x0100_ff00,
                    name: "Alice".to_string(),
                    equipment: [1, 2, 3, 4],
                    equipment_enchants: [vec![10], vec![], vec![20, 21], vec![]],
                    damage: 200_000,
                    hits: 300,
                    is_local: false,
                    provenance: DamageProvenance::Observed,
                    end_status: ParticipantEndStatus::Died { grave_type: 1830 },
                    pet: Some(PetInfo {
                        pet_type: 1234,
                        abilities: vec![404, 407],
                    }),
                    damage_taken: Some(5_000),
                    damage_taken_provenance: DamageTakenProvenance::Observed,
                    damage_taken_hits: None,
                    damage_blocked: None,
                    guarded_damage: None,
                    guarded_hits: None,
                    summon_damage: 0,
                    summon_hits: 0,
                    summons: Vec::new(),
                    weapons: Vec::new(),
                    packet_damage: 0,
                    packet_hits: 0,
                },
                FightParticipant {
                    object_id: 1000,
                    object_type: 0x0321,
                    skin_id: 0,
                    tex1: 0,
                    tex2: 0,
                    name: "You".to_string(),
                    equipment: [5, 6, 7, 8],
                    equipment_enchants: Default::default(),
                    damage: 0,
                    hits: 120,
                    is_local: true,
                    provenance: DamageProvenance::SelfPending,
                    end_status: ParticipantEndStatus::Nexused,
                    pet: None,
                    damage_taken: Some(1_200),
                    damage_taken_provenance: DamageTakenProvenance::Estimated,
                    damage_blocked: None,
                    guarded_damage: None,
                    guarded_hits: None,
                    summon_damage: 0,
                    summon_hits: 0,
                    summons: Vec::new(),
                    weapons: Vec::new(),
                    packet_damage: 0,
                    packet_hits: 0,
                    damage_taken_hits: None,
                },
            ],
            boss_uptime_ms: 0,
            boosts: Vec::new(),
            abilities: Vec::new(),
        }
    }

    #[test]
    fn fight_round_trips_dungeon_modifiers() {
        let mut db = CombatDatabase::open_in_memory().unwrap();
        let mut fight = sample_fight();
        fight.dungeon_modifiers = vec!["CHEF".to_string(), "REWARDING".to_string()];
        let id = db.insert_fight(&fight).unwrap();

        let loaded = db.fight_detail(id).unwrap().expect("fight");
        assert_eq!(loaded.dungeon_modifiers, vec!["CHEF", "REWARDING"]);
        let recent = db.recent_fights(10).unwrap();
        assert_eq!(recent[0].dungeon_modifiers, vec!["CHEF", "REWARDING"]);
    }

    #[test]
    fn v74_upgrade_folds_historical_jewel_anglers_into_sunken_treasure_card() {
        for old_version in [73, 74] {
            let temp = tempfile::tempdir().unwrap();
            let path = temp.path().join("combat.db");
            let mut db = CombatDatabase::open_writer(&path).unwrap();
            let mut treasure = sample_fight();
            treasure.dungeon = "Realm".into();
            treasure.boss_object_type = 34519;
            treasure.boss_name = "Sunken Treasure".into();
            treasure.local_char_id = 1;
            treasure.map_seed = 42;
            treasure.started_at = 1_000;
            treasure.ended_at = 5_000;
            let treasure_id = db.insert_fight(&treasure).unwrap();
            let mut angler_ids = Vec::new();
            for (idx, (start, end)) in [(1_100, 2_000), (1_500, 2_300)].into_iter().enumerate() {
                let mut angler = sample_fight();
                angler.dungeon = "Realm".into();
                angler.boss_object_type = 34520;
                angler.boss_name = "Jewel Angler".into();
                angler.local_char_id = 1;
                angler.map_seed = 42;
                angler.started_at = start;
                angler.ended_at = end;
                angler_ids.push((idx, db.insert_fight(&angler).unwrap()));
            }
            db.conn
                .execute_batch(&format!(
                    "DELETE FROM historical_repairs; PRAGMA user_version = {old_version}"
                ))
                .unwrap();
            db.close().unwrap();

            let mut db = CombatDatabase::open_writer(&path).unwrap();
            assert!(db.has_legacy_repairs().unwrap());
            finish_recurring_repairs(&mut db, None);

            let jewel_count: i64 = db
                .conn
                .query_row(
                    "SELECT COUNT(*) FROM fights WHERE boss_object_type = 34520",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(jewel_count, 2, "historical Jewel Anglers must be kept");
            let distinct_runs: i64 = db
                .conn
                .query_row(
                    "SELECT COUNT(DISTINCT encounter_run_id) FROM fights
                     WHERE id IN (SELECT id FROM fights WHERE boss_object_type IN (34519,34520))",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(distinct_runs, 1, "all rows must share one encounter run");
            let encounter_rows: i64 = db
                .conn
                .query_row(
                    "SELECT COUNT(*) FROM fights
                     WHERE id IN (SELECT id FROM fights WHERE boss_object_type IN (34519,34520))
                       AND encounter_id = 'sunken_treasure'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(encounter_rows, 3);
            assert!(db.fight_detail(treasure_id).unwrap().is_some());
            for (_, id) in angler_ids {
                let encounter: Option<String> = db
                    .conn
                    .query_row("SELECT encounter_id FROM fights WHERE id=?1", [id], |r| {
                        r.get(0)
                    })
                    .unwrap();
                assert_eq!(encounter.as_deref(), Some("sunken_treasure"));
            }
        }
    }

    #[test]
    fn v67_database_gains_the_mods_column() {
        let mut db = CombatDatabase::open_in_memory().unwrap();
        // Simulate a database written before mods were stored.
        db.conn
            .execute_batch(
                "ALTER TABLE fights DROP COLUMN mods;
                 PRAGMA user_version = 67;",
            )
            .unwrap();
        assert!(!db.column_exists("fights", "mods").unwrap());

        db.migrate(67).unwrap();

        assert!(db.column_exists("fights", "mods").unwrap());
        let version: i32 = db
            .conn
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .unwrap();
        assert_eq!(version, SCHEMA_VERSION);
        // The migrated column is readable through the normal insert/read path.
        let mut fight = sample_fight();
        fight.dungeon_modifiers = vec!["CHEF".to_string()];
        let id = db.insert_fight(&fight).unwrap();
        assert_eq!(
            db.fight_detail(id)
                .unwrap()
                .expect("fight")
                .dungeon_modifiers,
            vec!["CHEF"]
        );
    }

    #[test]
    fn schema71_upgrades_main_and_pr_databases_without_resetting_repairs() {
        let checkpoints = |db: &CombatDatabase| {
            db.conn
                .prepare(
                    "SELECT repair_id,cutoff,cursor,seed_cursor,time_cursor,text_cursor,complete
                     FROM historical_repairs ORDER BY repair_id",
                )
                .unwrap()
                .query_map([], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, i64>(1)?,
                        row.get::<_, i64>(2)?,
                        row.get::<_, i64>(3)?,
                        row.get::<_, i64>(4)?,
                        row.get::<_, String>(5)?,
                        row.get::<_, bool>(6)?,
                    ))
                })
                .unwrap()
                .collect::<SqlResult<Vec<_>>>()
                .unwrap()
        };
        for version in [67, 68, 69] {
            let temp = tempfile::tempdir().unwrap();
            let path = temp.path().join("combat.db");
            let mut db = CombatDatabase::open_writer(&path).unwrap();
            let mut fight = sample_fight();
            fight.dungeon_modifiers = vec!["CHEF".into(), "REWARDING".into()];
            let original = db.insert_fight(&fight).unwrap();
            assert_eq!(original, 1);
            if version < 69 {
                db.conn
                    .execute_batch(
                        "DROP TRIGGER queue_inserted_stat_card;
                         DROP TRIGGER queue_updated_stat_card;
                         DROP TRIGGER queue_updated_stat_participant;
                         DROP TABLE historical_repairs;
                         DROP TABLE historical_repair_groups;
                         DROP TABLE pending_stat_cards;
                         DROP TABLE pending_stat_card_retirements;
                         DROP TABLE applied_loot_proofs;
                         DROP TABLE pending_loot_proofs;
                         DROP TABLE fight_close_calls;
                         DROP TABLE legacy_combat_groups;
                         DROP TABLE legacy_combat_run_spans;
                         DROP INDEX idx_death_broadcasts_retry;
                         ALTER TABLE death_broadcasts DROP COLUMN next_attempt_at;
                         ALTER TABLE encounter_runs DROP COLUMN live_origin;",
                    )
                    .unwrap();
            } else {
                db.conn
                    .execute_batch(
                        "INSERT INTO historical_repairs
                         (repair_id,cutoff,cursor,seed_cursor,time_cursor,text_cursor,complete)
                     VALUES
                         ('encounter-grouping-v1',1,0,7,61000,'saved-run',0),
                         ('legacy-combat-044-classify',1,1,7,61000,'',1),
                         ('live-loot-proofs-v1',0,57,-2147483649,-9223372036854775808,'',0);
                     INSERT INTO historical_repair_groups
                         (encounter,char_id,dungeon,map_seed,run_id,last_ended)
                     VALUES('dungeon_run',1,'Mad Lab',42,'saved-run',61000);",
                    )
                    .unwrap();
            }
            db.insert_fight(&fight).unwrap();
            if version != 68 {
                db.conn
                    .execute_batch("ALTER TABLE fights DROP COLUMN mods")
                    .unwrap();
            }
            db.conn
                .execute_batch(&format!("PRAGMA user_version={version}"))
                .unwrap();
            let saved = if version == 69 {
                checkpoints(&db)
            } else {
                Vec::new()
            };
            db.close().unwrap();

            for reopen in 0..2 {
                let mut db = CombatDatabase::open_writer(&path).unwrap();
                assert_eq!(
                    db.conn
                        .query_row("PRAGMA user_version", [], |row| row.get::<_, i32>(0))
                        .unwrap(),
                    SCHEMA_VERSION,
                    "upgrading v{version}, reopen {reopen}",
                );
                assert!(db.column_exists("fights", "mods").unwrap());
                assert!(db
                    .column_exists("death_broadcasts", "next_attempt_at")
                    .unwrap());
                assert!(db.column_exists("death_broadcasts", "grave_type").unwrap());
                assert_eq!(db.fight_count().unwrap(), 2 + reopen);
                let loaded = db.fight_detail(original).unwrap().unwrap();
                assert_eq!(loaded.boss_name, fight.boss_name);
                assert_eq!(
                    loaded.dungeon_modifiers,
                    if version == 68 {
                        fight.dungeon_modifiers.clone()
                    } else {
                        Vec::new()
                    },
                );
                let mut current = checkpoints(&db);
                current.retain(|row| {
                    row.0 != "legacy-combat-072-classify"
                        && row.0 != "legacy-combat-075-group-sunken"
                });
                assert_eq!(current, saved, "v{version} repair checkpoints changed");
                assert_eq!(
                    db.conn
                        .query_row("SELECT COUNT(*) FROM historical_repair_groups", [], |row| {
                            row.get::<_, i64>(0)
                        })
                        .unwrap(),
                    i64::from(version == 69),
                );
                if reopen == 0 {
                    let id = db.insert_fight(&fight).unwrap();
                    assert_eq!(
                        db.fight_detail(id).unwrap().unwrap().dungeon_modifiers,
                        fight.dungeon_modifiers
                    );
                }
                db.close().unwrap();
            }
        }
    }

    #[test]
    fn schema71_fresh_database_has_modifiers_and_maintenance_without_legacy_jobs() {
        let db = CombatDatabase::open_in_memory().unwrap();
        assert_eq!(
            db.conn
                .query_row("PRAGMA user_version", [], |row| row.get::<_, i32>(0))
                .unwrap(),
            SCHEMA_VERSION,
        );
        assert!(db.column_exists("fights", "mods").unwrap());
        assert!(db
            .column_exists("death_broadcasts", "next_attempt_at")
            .unwrap());
        assert!(db.column_exists("death_broadcasts", "grave_type").unwrap());
        assert_eq!(db.fight_count().unwrap(), 0);
        assert!(!db.has_legacy_repairs().unwrap());
        assert_eq!(
            db.conn
                .query_row("SELECT COUNT(*) FROM historical_repairs", [], |row| row
                    .get::<_, i64>(0))
                .unwrap(),
            0,
        );
    }

    #[test]
    fn legacy_null_dungeon_modifiers_read_as_empty() {
        let mut db = CombatDatabase::open_in_memory().unwrap();
        let id = db.insert_fight(&sample_fight()).unwrap();
        db.conn
            .execute(
                "UPDATE fights SET mods = NULL WHERE id = ?1",
                rusqlite::params![id],
            )
            .unwrap();

        let loaded = db.fight_detail(id).unwrap().expect("fight");
        assert!(loaded.dungeon_modifiers.is_empty());
    }

    fn flawless_part(
        object_id: i32,
        name: &str,
        damage: i64,
        damage_taken: Option<i64>,
        end_status: ParticipantEndStatus,
    ) -> FightParticipant {
        FightParticipant {
            object_id,
            object_type: 0x0321,
            skin_id: 0,
            tex1: 0,
            tex2: 0,
            name: name.to_string(),
            equipment: [-1; 4],
            equipment_enchants: Default::default(),
            damage,
            hits: 100,
            is_local: false,
            provenance: DamageProvenance::Observed,
            end_status,
            pet: None,
            damage_taken,
            damage_taken_provenance: DamageTakenProvenance::Observed,
            damage_blocked: None,
            guarded_damage: None,
            guarded_hits: None,
            summon_damage: 0,
            summon_hits: 0,
            summons: Vec::new(),
            weapons: Vec::new(),
            packet_damage: 0,
            packet_hits: 0,
            damage_taken_hits: None,
        }
    }

    fn flawless_fight(
        dungeon: &str,
        boss_type: i32,
        participants: Vec<FightParticipant>,
    ) -> CompletedFight {
        CompletedFight {
            started_at: 1000,
            ended_at: 61_000,
            dungeon: dungeon.to_string(),
            dungeon_entered_at: None,
            dungeon_modifiers: Vec::new(),
            map_seed: 1,
            boss_object_type: boss_type,
            boss_name: String::new(),
            boss_max_hp: 100_000,
            boss_start_hp: 100_000,
            local_object_id: 10,
            local_char_id: 1,
            killed: true,
            reached_zero: true,
            joined_late: false,
            encounter_id: None,
            encounter_run_id: None,
            local_close_calls: 0,
            aux_member_count: None,
            spirits: 0,
            leisurely: false,
            petless: false,
            spectral_hm: false,
            shatters_hm: false,
            participants,
            boss_uptime_ms: 0,
            boosts: Vec::new(),
            abilities: Vec::new(),
        }
    }

    #[test]
    fn writer_enables_wal_busy_timeout_and_user_version() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("combat_history.db");
        let db = CombatDatabase::open_writer(&path).unwrap();

        let journal_mode: String = db
            .conn
            .query_row("PRAGMA journal_mode", [], |r| r.get(0))
            .unwrap();
        assert_eq!(journal_mode.to_ascii_lowercase(), "wal");
        let busy_timeout: i64 = db
            .conn
            .query_row("PRAGMA busy_timeout", [], |r| r.get(0))
            .unwrap();
        assert_eq!(busy_timeout, 5000);
        let version: i32 = db
            .conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(version, SCHEMA_VERSION);
    }

    #[test]
    fn loot_link_index_exists_for_fresh_and_migrated_databases() {
        for migrate in [false, true] {
            let mut db = CombatDatabase::open_in_memory().unwrap();
            let id = db.insert_fight(&sample_fight()).unwrap();
            if migrate {
                db.conn
                    .execute_batch(
                        "DROP INDEX idx_fights_loot_link;
                         PRAGMA user_version = 66;",
                    )
                    .unwrap();
                db.migrate(66).unwrap();
            }

            let columns: Vec<String> = db
                .conn
                .prepare("PRAGMA index_info(idx_fights_loot_link)")
                .unwrap()
                .query_map([], |row| row.get(2))
                .unwrap()
                .collect::<SqlResult<_>>()
                .unwrap();
            assert_eq!(
                columns,
                [
                    "map_seed",
                    "boss_object_type",
                    "killed",
                    "ended_at",
                    "started_at"
                ]
            );
            let version: i32 = db
                .conn
                .query_row("PRAGMA user_version", [], |row| row.get(0))
                .unwrap();
            assert_eq!(version, SCHEMA_VERSION);
            assert!(db.fight_detail(id).unwrap().is_some());
            let retained_index: i64 = db
                .conn
                .query_row(
                    "SELECT COUNT(*) FROM sqlite_master
                     WHERE type = 'index' AND name = 'idx_fights_ended'",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(retained_index, 1);
        }
    }

    #[test]
    fn loot_link_index_migration_failure_preserves_version_and_can_retry() {
        let mut db = CombatDatabase::open_in_memory().unwrap();
        db.conn
            .execute_batch(
                "DROP INDEX idx_fights_loot_link;
                 CREATE TABLE idx_fights_loot_link (id INTEGER);
                 PRAGMA user_version = 66;",
            )
            .unwrap();

        assert!(db.migrate(66).is_err());
        assert!(db.conn.is_autocommit());
        let version: i32 = db
            .conn
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .unwrap();
        assert_eq!(version, 66);

        db.conn
            .execute_batch("DROP TABLE idx_fights_loot_link;")
            .unwrap();
        db.migrate(66).unwrap();
        let version: i32 = db
            .conn
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .unwrap();
        assert_eq!(version, SCHEMA_VERSION);
    }

    #[test]
    fn loot_link_index_narrows_link_and_repair_queries() {
        let db = CombatDatabase::open_in_memory().unwrap();
        let queries = [
            "EXPLAIN QUERY PLAN
             SELECT id, encounter_run_id, ended_at FROM fights
             WHERE killed = 1 AND map_seed = ?1 AND boss_object_type = ?2
               AND ended_at >= ?3 AND started_at <= ?4
             ORDER BY ABS(ended_at - ?5) ASC, id ASC LIMIT 1",
            "EXPLAIN QUERY PLAN
             UPDATE fights SET killed = 1 WHERE id = (
                 SELECT id FROM fights
                 WHERE killed = 0 AND map_seed = ?1 AND boss_object_type = ?2
                   AND started_at <= ?3 AND ended_at >= ?4
                 ORDER BY ABS(ended_at - ?5) LIMIT 1
             )",
        ];
        for query in queries {
            let plan: Vec<String> = db
                .conn
                .prepare(query)
                .unwrap()
                .query_map(params![7, 8200, 0, 1_000_000, 61_000], |row| row.get(3))
                .unwrap()
                .collect::<SqlResult<_>>()
                .unwrap();
            assert!(
                plan.iter().any(|detail| {
                    detail.contains("idx_fights_loot_link")
                        && detail.contains("map_seed=?")
                        && detail.contains("boss_object_type=?")
                        && detail.contains("killed=?")
                        && detail.contains("ended_at>?")
                }),
                "{plan:?}"
            );
            assert!(
                !plan.iter().any(|detail| detail.starts_with("SCAN fights")),
                "{plan:?}"
            );
        }
    }

    #[test]
    fn database_size_is_explicit_and_path_based() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("combat_history.db");
        assert_eq!(CombatDatabase::database_size_bytes(&path), 0);

        let mut db = CombatDatabase::open_writer(&path).unwrap();
        db.insert_fight(&sample_fight()).unwrap();
        assert!(CombatDatabase::database_size_bytes(&path) > 0);
    }

    #[test]
    fn reader_is_read_only_at_explicit_path() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("combat_history.db");
        // The writer creates the schema before the UI reader opens.
        let _writer = CombatDatabase::open_writer(&path).unwrap();
        let reader = CombatDatabase::open_reader_at(&path).unwrap();
        assert!(reader
            .conn
            .execute("CREATE TABLE should_fail (x INTEGER)", [])
            .is_err());
    }

    #[test]
    fn reader_data_version_detects_inserts_updates_regrouping_and_deletes() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("combat_history.db");
        let mut writer = CombatDatabase::open_writer(&path).unwrap();
        let reader = CombatDatabase::open_reader_at(&path).unwrap();
        let mut version = reader.data_version().unwrap();
        assert_eq!(reader.data_version().unwrap(), version);

        let mut fight = sample_fight();
        fight.killed = false;
        let id = writer.insert_fight(&fight).unwrap();
        let next = reader.data_version().unwrap();
        assert_ne!(next, version);
        version = next;

        writer
            .mark_boss_killed_by_loot(fight.map_seed, fight.boss_object_type, fight.ended_at)
            .unwrap()
            .expect("loot proof updates the existing fight");
        let next = reader.data_version().unwrap();
        assert_ne!(next, version);
        assert_eq!(reader.fight_count().unwrap(), 1);
        version = next;

        writer
            .conn
            .execute(
                "UPDATE fights SET encounter_run_id = 'regrouped' WHERE id = ?1",
                params![id],
            )
            .unwrap();
        let next = reader.data_version().unwrap();
        assert_ne!(next, version);
        assert_eq!(reader.fight_count().unwrap(), 1);
        version = next;

        writer.delete_fight(id).unwrap();
        assert_ne!(reader.data_version().unwrap(), version);
        assert_eq!(reader.fight_count().unwrap(), 0);
    }

    #[test]
    fn two_combat_profiles_isolate_identical_fight_identifiers() {
        let temp = tempfile::tempdir().unwrap();
        let a_path = temp.path().join("a").join("combat_history.db");
        let b_path = temp.path().join("b").join("combat_history.db");
        let mut a = CombatDatabase::open_writer(&a_path).unwrap();
        let mut b = CombatDatabase::open_writer(&b_path).unwrap();

        // Identical fight identifiers (map_seed / timestamps), distinct data.
        let mut fight_a = sample_fight();
        fight_a.boss_name = "Profile A Boss".to_string();
        let mut fight_b = sample_fight();
        fight_b.boss_name = "Profile B Boss".to_string();
        let id_a = a.insert_fight(&fight_a).unwrap();
        let id_b = b.insert_fight(&fight_b).unwrap();
        assert_eq!(id_a, id_b, "each profile starts its own fight id space");

        assert_eq!(a.fight_count().unwrap(), 1);
        assert_eq!(b.fight_count().unwrap(), 1);
        let list_a = a.list_fights(&FightQuery::default(), 10).unwrap();
        let list_b = b.list_fights(&FightQuery::default(), 10).unwrap();
        assert_eq!(list_a[0].boss_name, "Profile A Boss");
        assert_eq!(list_b[0].boss_name, "Profile B Boss");
    }

    #[test]
    fn flawless_marker_set_when_finisher_takes_no_damage() {
        // Fungal Cavern (Crystal Worm Mother) is an Exaltation dungeon boss.
        let mut db = CombatDatabase::open_in_memory().unwrap();
        // Alice took nothing and was never hit; Bob took damage and was hit.
        let mut alice = flawless_part(600, "Alice", 40_000, None, ParticipantEndStatus::Present);
        alice.damage_taken_hits = Some(0);
        let mut bob = flawless_part(
            601,
            "Bob",
            40_000,
            Some(3_000),
            ParticipantEndStatus::Present,
        );
        bob.damage_taken_hits = Some(4);
        db.insert_fight(&flawless_fight("Fungal Cavern", 45712, vec![alice, bob]))
            .unwrap();
        let list = db.list_fights(&FightQuery::default(), 50).unwrap();
        assert_eq!(list.len(), 1);
        assert!(
            list[0].flawless,
            "Alice qualifies: heavy damage, zero taken"
        );
    }

    #[test]
    fn flawless_marker_needs_a_finisher_who_was_never_hit() {
        // Zero damage taken is not enough any more: a player who was hit but
        // blocked (or had every hit valued at zero) did not finish untouched.
        let mut db = CombatDatabase::open_in_memory().unwrap();
        let mut hit_but_unharmed =
            flawless_part(600, "Alice", 40_000, Some(0), ParticipantEndStatus::Present);
        hit_but_unharmed.damage_taken_hits = Some(3);
        db.insert_fight(&flawless_fight(
            "Fungal Cavern",
            45712,
            vec![hit_but_unharmed],
        ))
        .unwrap();
        let list = db.list_fights(&FightQuery::default(), 50).unwrap();
        assert!(
            !list[0].flawless,
            "a finisher who took hits is not flawless even at zero damage"
        );
        drop(db);

        // Same card, but the hits were recorded as none: flawless.
        let mut db = CombatDatabase::open_in_memory().unwrap();
        let mut untouched =
            flawless_part(600, "Alice", 40_000, Some(0), ParticipantEndStatus::Present);
        untouched.damage_taken_hits = Some(0);
        db.insert_fight(&flawless_fight("Fungal Cavern", 45712, vec![untouched]))
            .unwrap();
        let list = db.list_fights(&FightQuery::default(), 50).unwrap();
        assert!(list[0].flawless, "never hit, never damaged");

        // And a card from before hits-taken tracking (no count recorded) keeps the
        // damage-only reading rather than losing the marker.
        let mut legacy = CombatDatabase::open_in_memory().unwrap();
        legacy
            .insert_fight(&flawless_fight(
                "Fungal Cavern",
                45712,
                vec![flawless_part(
                    600,
                    "Alice",
                    40_000,
                    Some(0),
                    ParticipantEndStatus::Present,
                )],
            ))
            .unwrap();
        let list = legacy.list_fights(&FightQuery::default(), 50).unwrap();
        assert!(
            list[0].flawless,
            "a legacy card keeps the damage-only reading"
        );
    }

    #[test]
    fn flawless_marker_rejects_an_unmatched_observed_hit() {
        // A hit that could not be valued still proves the player was hit. It
        // records Partial provenance and zero valued hits; the marker must not
        // read that as "never hit".
        use crate::combat::types::DamageTakenProvenance;
        let mut db = CombatDatabase::open_in_memory().unwrap();
        let mut hit = flawless_part(600, "Alice", 40_000, Some(0), ParticipantEndStatus::Present);
        hit.damage_taken_hits = Some(0);
        hit.damage_taken_provenance = DamageTakenProvenance::Partial;
        db.insert_fight(&flawless_fight("Fungal Cavern", 45712, vec![hit]))
            .unwrap();
        let list = db.list_fights(&FightQuery::default(), 10).unwrap();
        assert!(
            !list[0].flawless,
            "an unmatched observed hit disqualifies even at zero taken"
        );
    }

    #[test]
    fn flawless_marker_exempts_exaltation_mini_bosses() {
        // Agonized Titan (0xb010) and Kogbold Flying Machine (0xc4ad) sit in
        // Exaltation dungeons but must never earn the flawless marker, even for
        // a roster that would otherwise qualify.
        let mut db = CombatDatabase::open_in_memory().unwrap();
        db.insert_fight(&flawless_fight(
            "Lost Halls",
            0xb010,
            vec![
                flawless_part(600, "Alice", 40_000, None, ParticipantEndStatus::Present),
                flawless_part(
                    601,
                    "Bob",
                    40_000,
                    Some(3_000),
                    ParticipantEndStatus::Present,
                ),
            ],
        ))
        .unwrap();
        db.insert_fight(&flawless_fight(
            "Kogbold Steamworks",
            0xc4ad,
            vec![
                flawless_part(700, "Cara", 40_000, None, ParticipantEndStatus::Present),
                flawless_part(
                    701,
                    "Dan",
                    40_000,
                    Some(3_000),
                    ParticipantEndStatus::Present,
                ),
            ],
        ))
        .unwrap();
        let list = db.list_fights(&FightQuery::default(), 50).unwrap();
        assert_eq!(list.len(), 2);
        assert!(
            list.iter().all(|s| !s.flawless),
            "exempt mini-bosses must never be flawless"
        );
    }

    fn secret_local_part(damage: i64, end_status: ParticipantEndStatus) -> FightParticipant {
        FightParticipant {
            object_id: 10,
            object_type: 0x0321,
            skin_id: 0,
            tex1: 0,
            tex2: 0,
            name: "You".to_string(),
            equipment: [-1; 4],
            equipment_enchants: Default::default(),
            damage,
            hits: 100,
            is_local: true,
            provenance: DamageProvenance::Observed,
            end_status,
            pet: None,
            damage_taken: None,
            damage_taken_provenance: DamageTakenProvenance::Observed,
            damage_blocked: None,
            guarded_damage: None,
            guarded_hits: None,
            summon_damage: 0,
            summon_hits: 0,
            summons: Vec::new(),
            weapons: Vec::new(),
            packet_damage: 0,
            packet_hits: 0,
            damage_taken_hits: None,
        }
    }

    fn assert_stat_filter_parity(db: &CombatDatabase, base: &FightQuery) {
        let cards = db.list_fights(base, i64::MAX).unwrap();
        for mask in 1..16 {
            let query = FightQuery {
                filter_lone_fighter: mask & 1 != 0,
                filter_last_hero: mask & 2 != 0,
                filter_most_damage_taken: mask & 4 != 0,
                filter_close_calls: mask & 8 != 0,
                ..base.clone()
            };
            let expected: Vec<FightSelection> = cards
                .iter()
                .filter(|s| {
                    (query.filter_lone_fighter && s.lone_fighter)
                        || (query.filter_last_hero && s.last_hero_standing)
                        || (query.filter_most_damage_taken && s.most_damage_taken)
                        || (query.filter_close_calls && s.local_close_calls > 0)
                })
                .map(FightSummary::selection)
                .collect();
            assert_eq!(
                db.selections_matching(&query).unwrap(),
                expected,
                "mask={mask}"
            );
            for limit in [0, 1, 3, 100] {
                let actual: Vec<_> = db
                    .list_fights(&query, limit)
                    .unwrap()
                    .iter()
                    .map(FightSummary::selection)
                    .collect();
                assert_eq!(
                    actual,
                    expected
                        .iter()
                        .take(limit as usize)
                        .cloned()
                        .collect::<Vec<_>>(),
                    "mask={mask}, limit={limit}"
                );
            }
        }
    }

    #[test]
    fn stat_sql_filters_preserve_standalone_and_encounter_semantics() {
        let mut db = CombatDatabase::open_in_memory().unwrap();
        for n in 0..18 {
            let status = match n % 3 {
                0 => ParticipantEndStatus::Present,
                1 => ParticipantEndStatus::Nexused,
                _ => ParticipantEndStatus::Died { grave_type: 1830 },
            };
            let mut local = secret_local_part(if n % 5 == 0 { 0 } else { 50_000 }, status);
            local.damage_taken = (n % 4 != 0).then_some(9_000);
            let mut other = flawless_part(
                600,
                "Alice",
                if n % 4 == 0 { 0 } else { 30_000 },
                Some(if n % 6 == 0 { 9_000 } else { 4_000 }),
                match n % 3 {
                    0 => ParticipantEndStatus::Nexused,
                    1 => ParticipantEndStatus::Present,
                    _ => ParticipantEndStatus::Died { grave_type: 1830 },
                },
            );
            if n % 5 == 0 {
                other.provenance = DamageProvenance::Unresolved;
            }
            let (dungeon, boss) = match n % 6 {
                0 => ("Fungal Cavern", 45712),
                1 => ("Lost Halls", 0xb010),
                2 => ("Lost Halls", 45073),
                3 => ("Cultist Hideout", 45231),
                4 => ("Snake Pit", 9),
                _ => ("Kogbold Steamworks", 0xc4ad),
            };
            let mut f = flawless_fight(dungeon, boss, vec![local.clone(), other.clone()]);
            f.local_close_calls = i32::from(n % 4 == 0);
            f.killed = n % 7 != 0;
            db.insert_fight(&f).unwrap();

            f.encounter_id = Some("dungeon_run".to_string());
            f.encounter_run_id = Some(format!("stat-run-{n:02}"));
            db.insert_fight(&f).unwrap();
            // Auxiliary-only participants affect Lone/Most but not Last Hero.
            // Large auxiliary damage-taken must not overwhelm anchor comparisons.
            let mut aux = f.clone();
            aux.boss_object_type = 999_999;
            aux.started_at = 900;
            aux.ended_at = 60_000;
            aux.local_close_calls = 0;
            local.object_id = 11;
            local.damage_taken = Some(0);
            other.damage_taken = Some(99_000);
            if n % 2 == 0 {
                other.object_id = 601;
            }
            other.end_status = ParticipantEndStatus::Present;
            aux.participants = vec![local, other];
            db.insert_fight(&aux).unwrap();
        }
        // Ensure all four filters have real positive cases.
        let local = secret_local_part(80_000, ParticipantEndStatus::Present);
        db.insert_fight(&flawless_fight("Fungal Cavern", 45712, vec![local]))
            .unwrap();
        let cards = db.list_fights(&FightQuery::default(), 100).unwrap();
        assert!(cards.iter().any(|s| s.lone_fighter));
        assert!(cards.iter().any(|s| s.last_hero_standing));
        assert!(cards.iter().any(|s| s.most_damage_taken));
        assert!(cards.iter().any(|s| s.local_close_calls > 0));
        for base in [
            FightQuery::default(),
            FightQuery {
                dungeon: Some("Lost Halls".to_string()),
                ..Default::default()
            },
            FightQuery {
                groups: Some(vec!["exaltation".to_string()]),
                ..Default::default()
            },
            FightQuery {
                player_name: Some("Alice".to_string()),
                char_id: Some(1),
                ..Default::default()
            },
            FightQuery {
                boss_object_type: Some(45073),
                after: Some(0),
                before: Some(2_000),
                ..Default::default()
            },
            FightQuery {
                text: Some("fungal".to_string()),
                participant_count: Some(2),
                ..Default::default()
            },
        ] {
            assert_stat_filter_parity(&db, &base);
        }
    }

    #[test]
    fn stat_sql_filters_share_curated_anchor_and_completion_rules() {
        let mut db = CombatDatabase::open_in_memory().unwrap();
        for (run, dungeon, phases) in [
            (
                "mv",
                "Moonlight Village",
                vec![
                    (20450, 1_000, 20_000, true),
                    (20451, 2_000, 10_000, true),
                    (20452, 3_000, 15_000, true),
                    (20493, 4_000, 30_000, false),
                ],
            ),
            (
                "cult",
                "Cultist Hideout",
                vec![(45225, 1_000, 30_000, true), (45231, 2_000, 20_000, true)],
            ),
            (
                "lost-halls",
                "Lost Halls",
                vec![(45073, 1_000, 20_000, true), (0xb010, 2_000, 30_000, true)],
            ),
            (
                "tower",
                "Realm",
                vec![(44894, 1_000, 20_000, true), (47909, 2_000, 30_000, false)],
            ),
            (
                "shatters",
                "The Shatters",
                vec![(29003, 1_000, 10_000, true), (29039, 2_000, 20_000, true)],
            ),
            (
                "nest",
                "The Nest",
                vec![(45556, 1_000, 10_000, true), (34604, 2_000, 20_000, false)],
            ),
        ] {
            for (boss, start, end, killed) in phases {
                let mut local = secret_local_part(50_000, ParticipantEndStatus::Present);
                local.damage_taken = Some(5_000);
                let mut f = flawless_fight(
                    dungeon,
                    boss,
                    vec![
                        local,
                        flawless_part(600, "Alice", 0, Some(1_000), ParticipantEndStatus::Nexused),
                    ],
                );
                f.started_at = start;
                f.ended_at = end;
                f.killed = killed;
                f.local_close_calls = 1;
                f.encounter_id = Some("dungeon_run".to_string());
                f.encounter_run_id = Some(run.to_string());
                db.insert_fight(&f).unwrap();
            }
        }
        assert_stat_filter_parity(&db, &FightQuery::default());
        // Late death evidence, completion corrections, and character reassignment
        // affect reads immediately; no persisted stat-flag backfill is needed.
        db.conn
            .execute(
                "UPDATE fight_participants SET end_status = 'died' WHERE is_local = 1",
                [],
            )
            .unwrap();
        db.conn
            .execute(
                "UPDATE fights SET killed = 1, local_char_id = 42 WHERE encounter_run_id = 'tower'",
                [],
            )
            .unwrap();
        assert_stat_filter_parity(&db, &FightQuery::default());
        let query = FightQuery {
            filter_close_calls: true,
            ..Default::default()
        };
        let before = db.selections_matching(&query).unwrap();
        db.delete_selection(&before[0]).unwrap();
        let after = db.selections_matching(&query).unwrap();
        assert_eq!(after.len() + 1, before.len());
        assert!(!after.contains(&before[0]));
        assert_stat_filter_parity(&db, &FightQuery::default());
    }

    #[test]
    fn close_call_selection_does_not_register_or_evaluate_secret_stats() {
        let mut db = CombatDatabase::open_in_memory().unwrap();
        let mut fight = flawless_fight("Snake Pit", 9, vec![]);
        fight.killed = false;
        fight.local_close_calls = 1;
        let id = db.insert_fight(&fight).unwrap();
        let query = FightQuery {
            filter_close_calls: true,
            ..Default::default()
        };
        assert_eq!(
            db.selections_matching(&query).unwrap(),
            vec![FightSelection::Single(id)]
        );
        let registrations: i64 = db
            .conn
            .query_row(
                "SELECT COUNT(*) FROM pragma_function_list WHERE name LIKE 'rh_stat_%'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(registrations, 0);
        let mut conds = Vec::new();
        db.apply_card_stat_filters(&query, true, &mut conds)
            .unwrap();
        assert!(!conds.join(" ").contains("fight_participants"));
    }

    #[test]
    fn legacy_combat_repairs_at_large_database_size() {
        let _ = a_boss_mark_id();
        if !crate::assets::get_asset_manager().is_loaded() {
            eprintln!("skipping asset-dependent large legacy repair comparison");
            return;
        }
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("combat.db");
        let db = large_combat_fixture(&path);
        db.conn.execute_batch("PRAGMA user_version=4").unwrap();
        db.close().unwrap();
        let reference_path = temp.path().join("reference.db");
        std::fs::copy(&path, &reference_path).unwrap();
        let mut reference = CombatDatabase {
            conn: Connection::open(&reference_path).unwrap(),
            loot_reader: None,
            boss_mark_ids_json: None,
        };
        let started = std::time::Instant::now();
        reference.migrate_legacy_reference(4).unwrap();
        println!("Former legacy Combat migration: {:?}", started.elapsed());
        let initial_size = std::fs::metadata(&path).unwrap().len();
        let started = std::time::Instant::now();
        let mut db = CombatDatabase::open_writer(&path).unwrap();
        println!("Deferred legacy schema-only open: {:?}", started.elapsed());
        let mut batches = 0;
        let mut slowest = std::time::Duration::ZERO;
        let started = std::time::Instant::now();
        loop {
            let step = std::time::Instant::now();
            db.historical_repair_batch(None).unwrap();
            slowest = slowest.max(step.elapsed());
            batches += 1;
            assert!(batches < 10_000);
            let pending:bool=db.conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM historical_repairs WHERE repair_id LIKE 'legacy-combat-%' AND complete=0)
                 OR EXISTS(SELECT 1 FROM legacy_combat_groups)
                 OR EXISTS(SELECT 1 FROM legacy_combat_run_spans)",
                [],|r|r.get(0),
            ).unwrap();
            if !pending {
                break;
            }
        }
        println!(
            "Deferred legacy repairs: {batches} batches, work={:?}, slowest={slowest:?}",
            started.elapsed()
        );
        assert_eq!(
            db.conn
                .query_row(
                    "SELECT COUNT(*) FROM pending_stat_card_retirements",
                    [],
                    |r| r.get::<_, i64>(0),
                )
                .unwrap(),
            0,
            "unawarded fights must not generate a per-fight retirement queue"
        );
        let headers = |db: &CombatDatabase| {
            db.conn.prepare(
            "SELECT id,encounter_id,encounter_run_id,dungeon,boss_name,boss_group FROM fights ORDER BY id"
        ).unwrap().query_map([],|r|Ok((
            r.get::<_,i64>(0)?,r.get::<_,Option<String>>(1)?,r.get::<_,Option<String>>(2)?,
            r.get::<_,String>(3)?,r.get::<_,String>(4)?,r.get::<_,Option<String>>(5)?,
        ))).unwrap().collect::<SqlResult<Vec<_>>>().unwrap()
        };
        assert_eq!(headers(&db), headers(&reference));
        let totals = |db: &CombatDatabase| {
            db.dungeon_time_totals()
                .unwrap()
                .into_iter()
                .map(|r| (r.dungeon, r.total_time_ms, r.completions))
                .collect::<Vec<_>>()
        };
        assert_eq!(totals(&db), totals(&reference));
        db.conn
            .execute_batch("PRAGMA wal_checkpoint(TRUNCATE)")
            .unwrap();
        reference
            .conn
            .execute_batch("PRAGMA wal_checkpoint(TRUNCATE)")
            .unwrap();
        println!(
            "Same-schema legacy fixture: before={:.2} MiB, former repair={:.2} MiB, deferred repair={:.2} MiB",
            initial_size as f64/1_048_576.0,
            std::fs::metadata(&reference_path).unwrap().len() as f64/1_048_576.0,
            std::fs::metadata(&path).unwrap().len() as f64/1_048_576.0,
        );
    }

    fn large_combat_fixture(path: &Path) -> CombatDatabase {
        let db = CombatDatabase::open_writer(path).unwrap();
        db.conn
            .execute_batch(
                "BEGIN;
             WITH RECURSIVE seq(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM seq WHERE n<12000)
             INSERT INTO fights
                 (started_at, ended_at, dungeon, map_seed, boss_object_type, boss_name,
                  boss_max_hp, boss_start_hp, local_object_id, local_char_id, killed,
                  encounter_run_id, encounter_id, boss_group, local_close_calls)
             SELECT n*1000, n*1000+500, 'Fungal Cavern', n, 45712,
                    'Synthetic Crystal Worm Mother', 100000, 100000, 10, 1, 1,
                    CASE WHEN n<=6000 THEN 'synthetic-'||((n-1)/3+1) END,
                    CASE WHEN n<=6000 THEN 'dungeon_run' END, 'exaltation',
                    CASE WHEN (CASE WHEN n<=6000 THEN (n-1)/3+1 ELSE n END)%251=0
                         THEN 1 ELSE 0 END
             FROM seq;
             INSERT INTO encounter_runs(run_id, encounter_id, dungeon, started_at, ended_at, killed)
             SELECT encounter_run_id, 'dungeon_run', 'Fungal Cavern',
                    MIN(started_at), MAX(ended_at), 1
             FROM fights WHERE encounter_run_id IS NOT NULL GROUP BY encounter_run_id;
             WITH RECURSIVE slots(n) AS (SELECT 0 UNION ALL SELECT n+1 FROM slots WHERE n<43)
             INSERT INTO fight_participants
                 (fight_id, object_id, object_type, name, equip0, equip1, equip2, equip3,
                  damage, hits, is_local, provenance, end_status, damage_taken, enchants)
             SELECT f.id, CASE WHEN s.n=0 THEN 10 ELSE 100+s.n END, 768,
                    'Player'||s.n,
                    2594, 2595, 2596, 2597,
                    CASE WHEN s.n=0 THEN 80000 WHEN f.local_close_calls>0 THEN 0 ELSE 1000 END,
                    10, s.n=0, 'observed',
                    CASE WHEN s.n>0 AND f.local_close_calls>0 THEN 'nexused' ELSE 'present' END,
                    CASE WHEN s.n=0 OR f.local_close_calls=0 THEN 5000 ELSE 1000 END,
                    '10000,10001,10002;10000,10001,10002;10000,10001,10002;10000,10001,10002'
             FROM fights f CROSS JOIN slots s WHERE s.n<43 OR f.id<=4000;
             COMMIT;
             PRAGMA wal_checkpoint(TRUNCATE);",
            )
            .unwrap();
        db
    }

    #[test]
    fn stat_sql_pages_and_selections_at_large_database_size() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("combat.db");
        let db = large_combat_fixture(&path);
        let reader = CombatDatabase::open_reader_at(&path).unwrap();
        let mut expected: Vec<(FightSelection, i64)> = (1..=2000)
            .filter(|n| n % 251 == 0)
            .map(|n| {
                (
                    FightSelection::Encounter(format!("synthetic-{n}")),
                    n * 3 * 1000 + 500,
                )
            })
            .chain(
                (6001..=12000)
                    .filter(|n| n % 251 == 0)
                    .map(|n| (FightSelection::Single(n), n * 1000 + 500)),
            )
            .collect();
        expected.sort_by(|a, b| b.1.cmp(&a.1));
        let expected: Vec<_> = expected
            .into_iter()
            .map(|(selection, _)| selection)
            .collect();
        assert_eq!(expected.len(), 31);
        println!(
            "Synthetic combat DB: {:.2} MiB, 12,000 fights / 520,000 participants",
            std::fs::metadata(&path).unwrap().len() as f64 / 1_048_576.0
        );
        let started = std::time::Instant::now();
        // Reproduce the former list+selection work against the same fixture.
        for _ in 0..2 {
            let query = FightQuery::default();
            let variants = reader.display_variants().unwrap();
            let mut candidates = reader
                .standalone_summaries(&query, i64::MAX, None, &variants)
                .unwrap();
            candidates.extend(
                reader
                    .encounter_summaries(&query, i64::MAX, None, &variants)
                    .unwrap(),
            );
            candidates.sort_by(|a, b| {
                b.ended_at
                    .cmp(&a.ended_at)
                    .then(b.started_at.cmp(&a.started_at))
            });
            let mut matches = Vec::new();
            for card in &candidates {
                reader.card_is_flawless(card).unwrap();
                let (lone, last, most) = reader.card_secret_stats(card).unwrap();
                if lone || last || most || card.local_close_calls > 0 {
                    matches.push(card.selection());
                }
            }
            assert_eq!(matches, expected);
        }
        println!(
            "Former full-candidate list + selection: {:?}",
            started.elapsed()
        );
        for mask in [1, 2, 4, 8, 15] {
            let query = FightQuery {
                filter_lone_fighter: mask & 1 != 0,
                filter_last_hero: mask & 2 != 0,
                filter_most_damage_taken: mask & 4 != 0,
                filter_close_calls: mask & 8 != 0,
                ..Default::default()
            };
            let started = std::time::Instant::now();
            let page = reader.list_fights(&query, 5).unwrap();
            let list_elapsed = started.elapsed();
            assert_eq!(
                page.iter().map(FightSummary::selection).collect::<Vec<_>>(),
                expected[..5]
            );
            let started = std::time::Instant::now();
            assert_eq!(reader.selections_matching(&query).unwrap(), expected);
            println!(
                "mask={mask}: list5={list_elapsed:?}, selections31={:?}",
                started.elapsed()
            );
            if mask == 1 {
                for encounter in [false, true] {
                    let mut conds = Vec::new();
                    reader
                        .apply_card_stat_filters(&query, encounter, &mut conds)
                        .unwrap();
                    let (from, index) = if encounter {
                        ("encounter_runs r", "idx_fights_run")
                    } else {
                        (
                            "fights f INDEXED BY idx_fights_ended",
                            "INTEGER PRIMARY KEY",
                        )
                    };
                    let mut stmt = reader
                        .conn
                        .prepare(&format!(
                            "EXPLAIN QUERY PLAN SELECT 1 FROM {from} WHERE {} LIMIT 5",
                            conds.join(" AND ")
                        ))
                        .unwrap();
                    let plan: Vec<String> = stmt
                        .query_map([], |row| row.get(3))
                        .unwrap()
                        .collect::<SqlResult<_>>()
                        .unwrap();
                    assert!(plan.iter().any(|s| s.contains(index)), "{plan:?}");
                    assert!(
                        plan.iter().any(|s| s.contains("idx_participants_fight")),
                        "{plan:?}"
                    );
                    assert!(!plan.iter().any(|s| s.starts_with("SCAN p ")), "{plan:?}");
                }
            }
        }
        drop(reader);
        drop(db);
        let _ = a_boss_mark_id();
        if !crate::assets::get_asset_manager().is_loaded() {
            eprintln!("skipping asset-dependent historical repair comparison");
            return;
        }
        let reference_path = temp.path().join("reference.db");
        std::fs::copy(&path, &reference_path).unwrap();
        let mut reference = CombatDatabase::open_writer(&reference_path).unwrap();
        let started = std::time::Instant::now();
        reference.backfill_encounter_runs().unwrap();
        let grouping = started.elapsed();
        let started = std::time::Instant::now();
        let reference_awards = reference.reconcile_stat_awards().unwrap();
        let awards = started.elapsed();
        let started = std::time::Instant::now();
        let reference_close_calls = reference.reconcile_close_calls().unwrap();
        println!(
            "Former startup: grouping={grouping:?}, awards={awards:?}, close_calls={:?}",
            started.elapsed()
        );
        let started = std::time::Instant::now();
        let mut deferred = CombatDatabase::open_writer(&path).unwrap();
        println!(
            "Schema-current writer open without historical work: {:?}",
            started.elapsed()
        );
        let loot = temp.path().join("empty_loot.db");
        let _loot = crate::loot::LootDatabase::open_writer(&loot, None).unwrap();
        let started = std::time::Instant::now();
        let mut slowest = std::time::Duration::ZERO;
        let mut batches = 0;
        loop {
            let batch_start = std::time::Instant::now();
            let batch = deferred.historical_repair_batch(Some(&loot)).unwrap();
            slowest = slowest.max(batch_start.elapsed());
            batches += 1;
            assert!(batches < 10_000);
            if !batch.pending {
                break;
            }
        }
        println!(
            "Deferred historical repair: {batches} batches, work={:?}, slowest={slowest:?}",
            started.elapsed()
        );
        deferred
            .conn
            .execute_batch("PRAGMA wal_checkpoint(TRUNCATE)")
            .unwrap();
        println!(
            "Repaired combat DB: {:.2} MiB",
            std::fs::metadata(&path).unwrap().len() as f64 / 1_048_576.0
        );
        let restored = deferred.persisted_combat_totals(&[1]).unwrap();
        assert_eq!(restored.stat_awards, reference_awards);
        assert_eq!(restored.close_calls, reference_close_calls);
    }

    #[test]
    fn lone_fighter_set_when_local_is_sole_damage_dealer() {
        let mut db = CombatDatabase::open_in_memory().unwrap();
        db.insert_fight(&flawless_fight(
            "Fungal Cavern",
            45712,
            vec![
                secret_local_part(80_000, ParticipantEndStatus::Present),
                // Other player present but dealt zero damage -> still solo.
                flawless_part(600, "Alice", 0, None, ParticipantEndStatus::Present),
            ],
        ))
        .unwrap();
        let list = db.list_fights(&FightQuery::default(), 50).unwrap();
        assert_eq!(list.len(), 1);
        assert!(
            list[0].lone_fighter,
            "local sole damage dealer -> lone fighter"
        );
        assert!(
            !list[0].last_hero_standing,
            "no dead/nexused other -> not last hero"
        );
    }

    #[test]
    fn lone_fighter_not_set_when_other_player_dealt_damage() {
        let mut db = CombatDatabase::open_in_memory().unwrap();
        db.insert_fight(&flawless_fight(
            "Fungal Cavern",
            45712,
            vec![
                secret_local_part(80_000, ParticipantEndStatus::Present),
                flawless_part(
                    600,
                    "Alice",
                    5_000,
                    None,
                    ParticipantEndStatus::Died { grave_type: 1830 },
                ),
            ],
        ))
        .unwrap();
        let list = db.list_fights(&FightQuery::default(), 50).unwrap();
        assert_eq!(list.len(), 1);
        assert!(
            !list[0].lone_fighter,
            "another damage dealer disqualifies solo"
        );
    }

    #[test]
    fn lone_fighter_skips_tracked_mini_bosses_of_a_main_boss_dungeon() {
        let mut db = CombatDatabase::open_in_memory().unwrap();
        // A solo Lost Halls mini-boss: local finished it with a teammate who only
        // died, which is exactly the shape the markers describe -- but it is not
        // the dungeon's boss, so the card earns none of them.
        db.insert_fight(&flawless_fight(
            "Lost Halls",
            0xb010,
            vec![
                secret_local_part(80_000, ParticipantEndStatus::Present),
                flawless_part(
                    600,
                    "Alice",
                    0,
                    None,
                    ParticipantEndStatus::Died { grave_type: 1830 },
                ),
            ],
        ))
        .unwrap();
        // The same mini-boss type in an unrestricted dungeon keeps its marker.
        db.insert_fight(&flawless_fight(
            "Kogbold Steamworks",
            0xc4ad,
            vec![secret_local_part(80_000, ParticipantEndStatus::Present)],
        ))
        .unwrap();
        // The dungeons' main bosses still earn them.
        db.insert_fight(&flawless_fight(
            "Lost Halls",
            45073,
            vec![secret_local_part(80_000, ParticipantEndStatus::Present)],
        ))
        .unwrap();
        db.insert_fight(&flawless_fight(
            "Cultist Hideout",
            45231,
            vec![secret_local_part(80_000, ParticipantEndStatus::Present)],
        ))
        .unwrap();

        let list = db.list_fights(&FightQuery::default(), 50).unwrap();
        let card = |boss: i32| {
            list.iter()
                .find(|s| s.boss_object_type == boss)
                .unwrap_or_else(|| panic!("card for {boss:#x}"))
        };
        let titan = card(0xb010);
        assert_eq!(titan.dungeon, "Lost Halls");
        assert!(
            !titan.lone_fighter,
            "a Lost Halls mini-boss is not a dungeon clear"
        );
        assert!(!titan.last_hero_standing && !titan.most_damage_taken);
        assert!(
            card(45073).lone_fighter,
            "Marble Colossus is the fight the marker describes"
        );
        assert!(card(45231).lone_fighter, "Malus is Cultist Hideout's boss");
        assert!(
            card(0xc4ad).lone_fighter,
            "other dungeons keep their mini-boss markers"
        );

        // The secret-stat filter agrees with the flags.
        let mut query = FightQuery::default();
        query.filter_lone_fighter = true;
        let filtered = db.list_fights(&query, 50).unwrap();
        assert!(!filtered.iter().any(|s| s.boss_object_type == 0xb010));
    }

    #[test]
    fn unattributed_damage_does_not_disqualify_solo() {
        let mut db = CombatDatabase::open_in_memory().unwrap();
        // Legacy card with anonymous ("Unknown"/unresolved) leftover damage but no
        // detected other player: still counts as a solo finish.
        let mut unknown = flawless_part(0, "Unknown", 12_000, None, ParticipantEndStatus::Present);
        unknown.provenance = DamageProvenance::Unresolved;
        db.insert_fight(&flawless_fight(
            "Fungal Cavern",
            45712,
            vec![
                secret_local_part(80_000, ParticipantEndStatus::Present),
                unknown,
            ],
        ))
        .unwrap();
        let list = db.list_fights(&FightQuery::default(), 50).unwrap();
        assert_eq!(list.len(), 1);
        assert!(
            list[0].lone_fighter,
            "unattributed damage must not break solo"
        );
        assert!(
            !list[0].last_hero_standing,
            "no detected dead/nexused other"
        );
    }

    #[test]
    fn last_hero_set_when_all_others_died_or_nexused() {
        let mut db = CombatDatabase::open_in_memory().unwrap();
        db.insert_fight(&flawless_fight(
            "Fungal Cavern",
            45712,
            vec![
                secret_local_part(50_000, ParticipantEndStatus::Present),
                flawless_part(
                    600,
                    "Alice",
                    30_000,
                    None,
                    ParticipantEndStatus::Died { grave_type: 1830 },
                ),
                flawless_part(601, "Bob", 20_000, None, ParticipantEndStatus::Nexused),
            ],
        ))
        .unwrap();
        let list = db.list_fights(&FightQuery::default(), 50).unwrap();
        assert_eq!(list.len(), 1);
        assert!(list[0].last_hero_standing, "sole survivor -> last hero");
        assert!(!list[0].lone_fighter, "others dealt damage -> not lone");
    }

    #[test]
    fn last_hero_not_set_when_another_survived() {
        let mut db = CombatDatabase::open_in_memory().unwrap();
        db.insert_fight(&flawless_fight(
            "Fungal Cavern",
            45712,
            vec![
                secret_local_part(50_000, ParticipantEndStatus::Present),
                flawless_part(600, "Alice", 30_000, None, ParticipantEndStatus::Present),
            ],
        ))
        .unwrap();
        let list = db.list_fights(&FightQuery::default(), 50).unwrap();
        assert_eq!(list.len(), 1);
        assert!(
            !list[0].last_hero_standing,
            "another survivor -> not last hero"
        );
    }

    #[test]
    fn secret_stats_only_for_exaltation_group() {
        let mut db = CombatDatabase::open_in_memory().unwrap();
        // Non-exaltation dungeon: even a perfect solo does not qualify.
        db.insert_fight(&flawless_fight(
            "Snake Pit",
            9,
            vec![secret_local_part(80_000, ParticipantEndStatus::Present)],
        ))
        .unwrap();
        let list = db.list_fights(&FightQuery::default(), 50).unwrap();
        assert_eq!(list.len(), 1);
        assert!(!list[0].lone_fighter);
        assert!(!list[0].last_hero_standing);
        assert!(!list[0].most_damage_taken);
    }

    #[test]
    fn most_damage_taken_set_when_local_leads_team() {
        let mut db = CombatDatabase::open_in_memory().unwrap();
        let mut me = secret_local_part(50_000, ParticipantEndStatus::Present);
        me.damage_taken = Some(9_000);
        db.insert_fight(&flawless_fight(
            "Fungal Cavern",
            45712,
            vec![
                me,
                flawless_part(
                    600,
                    "Alice",
                    30_000,
                    Some(4_000),
                    ParticipantEndStatus::Present,
                ),
                flawless_part(
                    601,
                    "Bob",
                    20_000,
                    Some(1_000),
                    ParticipantEndStatus::Present,
                ),
            ],
        ))
        .unwrap();
        let list = db.list_fights(&FightQuery::default(), 50).unwrap();
        assert_eq!(list.len(), 1);
        assert!(
            list[0].most_damage_taken,
            "local took strictly the most damage"
        );
    }

    #[test]
    fn most_damage_taken_not_set_when_teammate_took_more() {
        let mut db = CombatDatabase::open_in_memory().unwrap();
        let mut me = secret_local_part(50_000, ParticipantEndStatus::Present);
        me.damage_taken = Some(3_000);
        db.insert_fight(&flawless_fight(
            "Fungal Cavern",
            45712,
            vec![
                me,
                flawless_part(
                    600,
                    "Alice",
                    30_000,
                    Some(8_000),
                    ParticipantEndStatus::Present,
                ),
            ],
        ))
        .unwrap();
        let list = db.list_fights(&FightQuery::default(), 50).unwrap();
        assert_eq!(list.len(), 1);
        assert!(
            !list[0].most_damage_taken,
            "a teammate took more -> no award"
        );
    }

    #[test]
    fn most_damage_taken_not_set_for_solo_card() {
        let mut db = CombatDatabase::open_in_memory().unwrap();
        let mut me = secret_local_part(80_000, ParticipantEndStatus::Present);
        me.damage_taken = Some(9_000);
        db.insert_fight(&flawless_fight("Fungal Cavern", 45712, vec![me]))
            .unwrap();
        let list = db.list_fights(&FightQuery::default(), 50).unwrap();
        assert_eq!(list.len(), 1);
        assert!(
            !list[0].most_damage_taken,
            "no team -> no most-damage-taken award"
        );
    }

    #[test]
    fn reconcile_stat_awards_is_idempotent() {
        let mut db = CombatDatabase::open_in_memory().unwrap();
        db.insert_fight(&flawless_fight(
            "Fungal Cavern",
            45712,
            vec![
                secret_local_part(80_000, ParticipantEndStatus::Present),
                flawless_part(600, "Alice", 0, None, ParticipantEndStatus::Present),
            ],
        ))
        .unwrap();
        let first = db.reconcile_stat_awards().unwrap();
        assert_eq!(
            first.get(&1).copied(),
            Some((1, 0, 0)),
            "one lone-fighter award for char 1"
        );
        // Totals are authoritative and self-healing: re-running yields the same
        // absolute totals (no double count).
        let second = db.reconcile_stat_awards().unwrap();
        assert_eq!(
            second.get(&1).copied(),
            Some((1, 0, 0)),
            "totals stay stable across runs"
        );
    }

    #[test]
    fn targeted_stat_awards_reconcile_only_selected_card() {
        let mut db = CombatDatabase::open_in_memory().unwrap();
        let selected_id = db
            .insert_fight(&flawless_fight(
                "Fungal Cavern",
                45712,
                vec![
                    secret_local_part(80_000, ParticipantEndStatus::Present),
                    flawless_part(600, "Alice", 0, None, ParticipantEndStatus::Present),
                ],
            ))
            .unwrap();
        let unrelated_id = db
            .insert_fight(&flawless_fight(
                "Fungal Cavern",
                45712,
                vec![secret_local_part(80_000, ParticipantEndStatus::Present)],
            ))
            .unwrap();

        let totals = db
            .reconcile_stat_awards_for_selections(&[FightSelection::Single(selected_id)])
            .unwrap();

        assert_eq!(totals.get(&1).copied(), Some((1, 0, 0)));
        let ledger_count: i64 = db
            .conn
            .query_row("SELECT COUNT(*) FROM stat_awards", [], |row| row.get(0))
            .unwrap();
        assert_eq!(ledger_count, 1);
        let unrelated_key = format!("S{unrelated_id}");
        let unrelated_count: i64 = db
            .conn
            .query_row(
                "SELECT COUNT(*) FROM stat_awards WHERE card_key = ?1",
                params![unrelated_key],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(unrelated_count, 0);
    }

    #[test]
    fn targeted_stat_awards_correct_late_group_disqualifier() {
        let mut db = CombatDatabase::open_in_memory().unwrap();
        let run_id = "late-disqualifier".to_string();
        let mut boss = flawless_fight(
            "Fungal Cavern",
            45712,
            vec![
                secret_local_part(80_000, ParticipantEndStatus::Present),
                flawless_part(600, "Alice", 0, None, ParticipantEndStatus::Present),
            ],
        );
        boss.encounter_id = Some("test-run".to_string());
        boss.encounter_run_id = Some(run_id.clone());
        db.insert_fight(&boss).unwrap();

        let first = db
            .reconcile_stat_awards_for_selections(&[FightSelection::Encounter(run_id.clone())])
            .unwrap();
        assert_eq!(first.get(&1).copied(), Some((1, 0, 0)));

        let mut late = flawless_fight(
            "Fungal Cavern",
            45712,
            vec![flawless_part(
                601,
                "Bob",
                5_000,
                None,
                ParticipantEndStatus::Present,
            )],
        );
        late.encounter_id = Some("test-run".to_string());
        late.encounter_run_id = Some(run_id.clone());
        late.started_at += 1;
        late.ended_at += 1;
        db.insert_fight(&late).unwrap();

        let corrected = db
            .reconcile_stat_awards_for_selections(&[FightSelection::Encounter(run_id.clone())])
            .unwrap();
        assert_eq!(corrected.get(&1).copied(), Some((0, 0, 0)));
        let flags: (i64, i64, i64) = db
            .conn
            .query_row(
                "SELECT lone, last, most FROM stat_awards WHERE card_key = ?1",
                params![format!("E{run_id}")],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(flags, (0, 0, 0));
    }

    #[test]
    fn targeted_stat_awards_preserve_excluded_ledger_rows() {
        let mut db = CombatDatabase::open_in_memory().unwrap();
        let id = db
            .insert_fight(&flawless_fight(
                "Fungal Cavern",
                45712,
                vec![secret_local_part(80_000, ParticipantEndStatus::Present)],
            ))
            .unwrap();
        let key = format!("S{id}");
        db.conn
            .execute(
                "INSERT INTO stat_awards (card_key, char_id, lone, last, most)
                 VALUES (?1, 1, 1, 1, 1)",
                params![&key],
            )
            .unwrap();
        db.conn
            .execute(
                "UPDATE fights SET boss_group = NULL WHERE id = ?1",
                params![id],
            )
            .unwrap();

        let totals = db
            .reconcile_stat_awards_for_selections(&[
                FightSelection::Single(id),
                FightSelection::Single(i64::MAX),
            ])
            .unwrap();

        assert!(totals.is_empty());
        let flags: (i64, i64, i64) = db
            .conn
            .query_row(
                "SELECT lone, last, most FROM stat_awards WHERE card_key = ?1",
                params![key],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(flags, (1, 1, 1));
    }

    #[test]
    fn targeted_stat_awards_preserve_non_exaltation_ledger_row() {
        let mut db = CombatDatabase::open_in_memory().unwrap();
        let id = db
            .insert_fight(&flawless_fight(
                "Snake Pit",
                9,
                vec![secret_local_part(80_000, ParticipantEndStatus::Present)],
            ))
            .unwrap();
        let key = format!("S{id}");
        db.conn
            .execute(
                "INSERT INTO stat_awards (card_key, char_id, lone, last, most)
                 VALUES (?1, 1, 1, 1, 1)",
                params![&key],
            )
            .unwrap();

        let totals = db
            .reconcile_stat_awards_for_selections(&[FightSelection::Single(id)])
            .unwrap();

        assert!(totals.is_empty());
        let flags: (i64, i64, i64) = db
            .conn
            .query_row(
                "SELECT lone, last, most FROM stat_awards WHERE card_key = ?1",
                params![key],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(flags, (1, 1, 1));
    }

    #[test]
    fn targeted_stat_awards_preserve_zero_owner_ledger_row() {
        let mut db = CombatDatabase::open_in_memory().unwrap();
        let id = db
            .insert_fight(&flawless_fight(
                "Fungal Cavern",
                45712,
                vec![secret_local_part(80_000, ParticipantEndStatus::Present)],
            ))
            .unwrap();
        let key = format!("S{id}");
        db.conn
            .execute(
                "INSERT INTO stat_awards (card_key, char_id, lone, last, most)
                 VALUES (?1, 1, 1, 1, 1)",
                params![&key],
            )
            .unwrap();
        db.conn
            .execute(
                "UPDATE fights SET local_char_id = 0 WHERE id = ?1",
                params![id],
            )
            .unwrap();

        let totals = db
            .reconcile_stat_awards_for_selections(&[FightSelection::Single(id)])
            .unwrap();

        assert!(totals.is_empty());
        let flags: (i64, i64, i64) = db
            .conn
            .query_row(
                "SELECT lone, last, most FROM stat_awards WHERE card_key = ?1",
                params![key],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(flags, (1, 1, 1));
    }

    #[test]
    fn targeted_stat_awards_return_old_and_new_owner_totals() {
        let mut db = CombatDatabase::open_in_memory().unwrap();
        let id = db
            .insert_fight(&flawless_fight(
                "Fungal Cavern",
                45712,
                vec![secret_local_part(80_000, ParticipantEndStatus::Present)],
            ))
            .unwrap();
        db.reconcile_stat_awards_for_selections(&[FightSelection::Single(id)])
            .unwrap();
        db.conn
            .execute(
                "UPDATE fights SET local_char_id = 2 WHERE id = ?1",
                params![id],
            )
            .unwrap();

        let totals = db
            .reconcile_stat_awards_for_selections(&[FightSelection::Single(id)])
            .unwrap();

        assert_eq!(totals.get(&1).copied(), Some((0, 0, 0)));
        assert_eq!(totals.get(&2).copied(), Some((1, 0, 0)));
    }

    #[test]
    fn full_stat_awards_return_zero_for_displaced_owner() {
        let mut db = CombatDatabase::open_in_memory().unwrap();
        let id = db
            .insert_fight(&flawless_fight(
                "Fungal Cavern",
                45712,
                vec![secret_local_part(80_000, ParticipantEndStatus::Present)],
            ))
            .unwrap();
        let initial = db.reconcile_stat_awards().unwrap();
        assert_eq!(initial.get(&1).copied(), Some((1, 0, 0)));
        db.conn
            .execute(
                "UPDATE fights SET local_char_id = 2 WHERE id = ?1",
                params![id],
            )
            .unwrap();

        let corrected = db.reconcile_stat_awards().unwrap();

        assert_eq!(corrected.get(&1).copied(), Some((0, 0, 0)));
        assert_eq!(corrected.get(&2).copied(), Some((1, 0, 0)));
    }

    #[test]
    fn targeted_stat_awards_keep_secret_stat_group_guard() {
        let mut db = CombatDatabase::open_in_memory().unwrap();
        let id = db
            .insert_fight(&flawless_fight(
                "Snake Pit",
                9,
                vec![secret_local_part(80_000, ParticipantEndStatus::Present)],
            ))
            .unwrap();
        db.conn
            .execute(
                "UPDATE fights SET boss_group = ?1 WHERE id = ?2",
                params![crate::assets::BossGroup::Exaltation.as_str(), id],
            )
            .unwrap();

        let totals = db
            .reconcile_stat_awards_for_selections(&[FightSelection::Single(id)])
            .unwrap();

        assert_eq!(totals.get(&1).copied(), Some((0, 0, 0)));
    }

    #[test]
    fn targeted_and_full_stat_awards_are_equivalent() {
        let mut db = CombatDatabase::open_in_memory().unwrap();
        let first_id = db
            .insert_fight(&flawless_fight(
                "Fungal Cavern",
                45712,
                vec![
                    secret_local_part(80_000, ParticipantEndStatus::Present),
                    flawless_part(600, "Alice", 0, None, ParticipantEndStatus::Present),
                ],
            ))
            .unwrap();
        let mut second = flawless_fight(
            "Fungal Cavern",
            45712,
            vec![secret_local_part(80_000, ParticipantEndStatus::Present)],
        );
        second.local_char_id = 2;
        let second_id = db.insert_fight(&second).unwrap();

        let run_id = "equivalent-group".to_string();
        let mut grouped = flawless_fight(
            "Fungal Cavern",
            45712,
            vec![secret_local_part(80_000, ParticipantEndStatus::Present)],
        );
        grouped.encounter_id = Some("equivalent-group".to_string());
        grouped.encounter_run_id = Some(run_id.clone());
        db.insert_fight(&grouped).unwrap();

        let targeted = db
            .reconcile_stat_awards_for_selections(&[
                FightSelection::Single(first_id),
                FightSelection::Single(second_id),
                FightSelection::Encounter(run_id),
            ])
            .unwrap();
        let full = db.reconcile_stat_awards().unwrap();

        assert_eq!(targeted, full);
    }

    #[test]
    fn cross_card_completion_mutators_remain_non_exaltation() {
        for (dragon_type, _) in crate::assets::lod_dragon_chest_pairs() {
            assert_ne!(
                crate::assets::boss_group("Legacy Lair of Draconis", *dragon_type, ""),
                Some(crate::assets::BossGroup::Exaltation)
            );
        }
        assert_ne!(
            crate::assets::boss_group(
                "Legacy Lair of Draconis",
                crate::assets::LEGACY_LOD_IVORY_BOSS,
                ""
            ),
            Some(crate::assets::BossGroup::Exaltation)
        );
        assert_ne!(
            crate::assets::boss_group("Realm", 47909, "Towering Perfection"),
            Some(crate::assets::BossGroup::Exaltation)
        );
    }

    #[test]
    fn reconcile_close_calls_sums_per_character_from_cards() {
        let mut db = CombatDatabase::open_in_memory().unwrap();
        let mut f1 = sample_fight();
        f1.local_char_id = 777;
        f1.local_close_calls = 2;
        f1.encounter_run_id = None;
        db.insert_fight(&f1).unwrap();

        let mut f2 = sample_fight();
        f2.local_char_id = 777;
        f2.local_close_calls = 3;
        db.insert_fight(&f2).unwrap();

        let mut f3 = sample_fight();
        f3.local_char_id = 888;
        f3.local_close_calls = 1;
        db.insert_fight(&f3).unwrap();

        // A row with no close calls contributes nothing and no phantom char id.
        let mut f4 = sample_fight();
        f4.local_char_id = 999;
        f4.local_close_calls = 0;
        db.insert_fight(&f4).unwrap();

        let totals = db.reconcile_close_calls().unwrap();
        assert_eq!(
            totals.get(&777).copied(),
            Some(5),
            "summed across the char's cards"
        );
        assert_eq!(totals.get(&888).copied(), Some(1));
        assert_eq!(totals.get(&999), None, "zero-close-call char is omitted");

        // Self-healing: re-running yields identical absolute totals.
        let again = db.reconcile_close_calls().unwrap();
        assert_eq!(again.get(&777).copied(), Some(5));
    }

    #[test]
    fn find_killed_fight_matches_within_window() {
        let mut db = CombatDatabase::open_in_memory().unwrap();
        let id = db
            .insert_fight(&flawless_fight(
                "Fungal Cavern",
                45712,
                vec![flawless_part(
                    600,
                    "Alice",
                    40_000,
                    None,
                    ParticipantEndStatus::Present,
                )],
            ))
            .unwrap();

        // Drop right at the kill time correlates to the single fight card.
        let hit = db.find_killed_fight(1, 45712, 61_000).unwrap();
        assert_eq!(hit, Some(FightSelection::Single(id)));

        // Drop long after the kill still matches inside the trailing window.
        let late = db
            .find_killed_fight(1, 45712, 61_000 + LOOT_LINK_POST_MS)
            .unwrap();
        assert_eq!(late, Some(FightSelection::Single(id)));

        // Unknown instance, wrong mob, and out-of-window all miss.
        assert_eq!(db.find_killed_fight(0, 45712, 61_000).unwrap(), None);
        assert_eq!(db.find_killed_fight(1, 1, 61_000).unwrap(), None);
        assert_eq!(
            db.find_killed_fight(1, 45712, 61_000 + LOOT_LINK_POST_MS + 1)
                .unwrap(),
            None
        );
    }

    #[test]
    fn find_killed_fight_index_preserves_boundaries_and_nearest_ties() {
        let mut db = CombatDatabase::open_in_memory().unwrap();
        let mut fight = flawless_fight("Realm", 8200, vec![]);
        fight.started_at = 1_000;
        fight.ended_at = 60_000;
        let first = db.insert_fight(&fight).unwrap();
        fight.ended_at = 62_000;
        db.insert_fight(&fight).unwrap();
        fight.ended_at = 61_000;
        fight.killed = false;
        db.insert_fight(&fight).unwrap();
        fight.killed = true;
        fight.map_seed = 99;
        db.insert_fight(&fight).unwrap();
        fight.map_seed = 1;
        fight.boss_object_type = 99999;
        db.insert_fight(&fight).unwrap();
        fight.boss_object_type = 8200;
        fight.started_at = 10_000_000;
        fight.ended_at = 10_060_000;
        db.insert_fight(&fight).unwrap();

        for indexed in [true, false] {
            if !indexed {
                db.conn
                    .execute_batch("DROP INDEX idx_fights_loot_link")
                    .unwrap();
            }
            assert_eq!(
                db.find_killed_fight(1, 8200, 61_000).unwrap(),
                Some(FightSelection::Single(first)),
                "equal-distance links use the older id, indexed={indexed}"
            );
            assert_eq!(
                db.find_killed_fight(1, 8200, 1_000 - LOOT_LINK_PRE_MS)
                    .unwrap(),
                Some(FightSelection::Single(first))
            );
            assert_eq!(
                db.find_killed_fight(1, 8200, 1_000 - LOOT_LINK_PRE_MS - 1)
                    .unwrap(),
                None
            );
            assert_eq!(
                db.find_killed_fight(1, 8200, 62_000 + LOOT_LINK_POST_MS)
                    .unwrap(),
                Some(FightSelection::Single(first + 1))
            );
            assert_eq!(
                db.find_killed_fight(1, 8200, 62_000 + LOOT_LINK_POST_MS + 1)
                    .unwrap(),
                None
            );
        }
    }

    #[test]
    fn distinct_bosses_and_filter_coalesce_reskin_variants() {
        let mut db = CombatDatabase::open_in_memory().unwrap();
        // Base variant fought earlier, reskin variant later in the same history.
        let mut base = flawless_fight("Realm", 3412, vec![]);
        base.boss_name = "Grand Sphinx".to_string();
        base.started_at = 1_000;
        base.ended_at = 2_000;
        db.insert_fight(&base).unwrap();
        let mut reskin = flawless_fight("Realm", 22000, vec![]);
        reskin.boss_name = "Withered Sphinx".to_string();
        reskin.started_at = 3_000;
        reskin.ended_at = 4_000;
        db.insert_fight(&reskin).unwrap();

        // One suggestion for the encounter, labelled by the latest variant.
        let bosses = db.distinct_bosses().unwrap();
        let sphinx: Vec<_> = bosses
            .iter()
            .filter(|(t, _)| *t == 3412 || *t == 22000)
            .collect();
        assert_eq!(sphinx.len(), 1, "one suggestion per encounter");
        assert_eq!(
            sphinx[0].0, 22000,
            "keyed by the most recently fought variant (its sprite)"
        );
        assert_eq!(
            sphinx[0].1, "Withered Sphinx",
            "labelled by the most recently fought variant"
        );

        // Filtering the canonical encounter matches the reskin fight too.
        let q = FightQuery {
            boss_object_type: Some(3412),
            ..Default::default()
        };
        let hits = db.list_fights(&q, 50).unwrap();
        let types: std::collections::HashSet<i32> =
            hits.iter().map(|f| f.boss_object_type).collect();
        assert!(hits.len() >= 2, "both variants returned: {types:?}");
    }

    #[test]
    fn find_killed_fight_links_reskin_variant() {
        // Season 31 records Janus fights against the "Infested" reskin (46385)
        // while the bag is attributed to canonical Janus (8200, via the Mark of
        // Janus rule). The two must still link so the bag surfaces on the card.
        let mut db = CombatDatabase::open_in_memory().unwrap();
        let id = db
            .insert_fight(&flawless_fight(
                "Realm",
                46385,
                vec![flawless_part(
                    600,
                    "Alice",
                    40_000,
                    None,
                    ParticipantEndStatus::Present,
                )],
            ))
            .unwrap();
        assert_eq!(
            db.find_killed_fight(1, 8200, 61_000).unwrap(),
            Some(FightSelection::Single(id))
        );
        // An unrelated type in the same instance/window still misses.
        assert_eq!(db.find_killed_fight(1, 99999, 61_000).unwrap(), None);
    }

    #[test]
    fn find_killed_fight_ignores_escaped_runs() {
        let mut db = CombatDatabase::open_in_memory().unwrap();
        let mut escaped = flawless_fight(
            "Fungal Cavern",
            45712,
            vec![flawless_part(
                600,
                "Alice",
                40_000,
                None,
                ParticipantEndStatus::Present,
            )],
        );
        escaped.killed = false;
        db.insert_fight(&escaped).unwrap();
        assert_eq!(db.find_killed_fight(1, 45712, 61_000).unwrap(), None);
    }

    #[test]
    fn find_killed_fight_translates_lod_chest_to_dragon() {
        let mut db = CombatDatabase::open_in_memory().unwrap();
        let id = db
            .insert_fight(&flawless_fight(
                "Legacy Lair of Draconis",
                30019, // Pyyr the Wicked
                vec![flawless_part(
                    600,
                    "Alice",
                    40_000,
                    None,
                    ParticipantEndStatus::Present,
                )],
            ))
            .unwrap();
        // A bag emitted by Pyyr's loot balloon chest (30034) resolves back to the
        // dragon's killed fight, not a (nonexistent) chest fight.
        let hit = db.find_killed_fight(1, 30034, 61_000).unwrap();
        assert_eq!(hit, Some(FightSelection::Single(id)));
    }

    #[test]
    fn lod_chest_loot_completes_matching_dragon_after_deferred_repair() {
        let temp = tempfile::tempdir().unwrap();
        let combat_path = temp.path().join("combat_history.db");
        let loot_path = temp.path().join("loot_history.db");

        // A loot DB whose only drop is Pyyr's chest (30034) in instance seed 7.
        {
            let conn = Connection::open(&loot_path).unwrap();
            conn.execute_batch(
                "CREATE TABLE loot_drops (id INTEGER PRIMARY KEY, map_seed INTEGER, mob_type INTEGER, timestamp INTEGER);
                 CREATE TABLE loot_items(drop_id INTEGER, item_id INTEGER);
                 INSERT INTO loot_drops (map_seed, mob_type, timestamp) VALUES (7, 30034, 65000);",
            )
            .unwrap();
        }

        // A combat DB with an escaped Pyyr in the same instance/window, plus a
        // same-type escaped dragon in a different instance that must stay escaped.
        {
            let mut db = CombatDatabase::open_writer(&combat_path).unwrap();
            let mut hit = flawless_fight("Legacy Lair of Draconis", 30019, vec![]);
            hit.map_seed = 7;
            hit.killed = false;
            hit.reached_zero = false;
            db.insert_fight(&hit).unwrap();
            let mut other = flawless_fight("Legacy Lair of Draconis", 30019, vec![]);
            other.map_seed = 99;
            other.killed = false;
            other.reached_zero = false;
            db.insert_fight(&other).unwrap();
        }

        // Deferred maintenance completes only the dragon
        // whose chest bag was recorded in the same instance.
        let mut db = CombatDatabase::open_writer_with_loot(&combat_path, Some(&loot_path)).unwrap();
        assert_eq!(
            db.conn
                .query_row("SELECT SUM(killed) FROM fights", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            0
        );
        finish_recurring_repairs(&mut db, Some(&loot_path));
        let killed_seed7: i64 = db
            .conn
            .query_row("SELECT killed FROM fights WHERE map_seed = 7", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(killed_seed7, 1, "chest loot completes the matching dragon");
        let killed_seed99: i64 = db
            .conn
            .query_row("SELECT killed FROM fights WHERE map_seed = 99", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(killed_seed99, 0, "a different instance is untouched");
    }

    #[test]
    fn lod_chest_loot_completes_only_the_nearest_dragon_fragment() {
        let temp = tempfile::tempdir().unwrap();
        let combat_path = temp.path().join("combat_history.db");
        let loot_path = temp.path().join("loot_history.db");

        // Pyyr's chest (30034) drops once, close to the second fragment's end.
        {
            let conn = Connection::open(&loot_path).unwrap();
            conn.execute_batch(
                "CREATE TABLE loot_drops (id INTEGER PRIMARY KEY, map_seed INTEGER, mob_type INTEGER, timestamp INTEGER);
                 CREATE TABLE loot_items(drop_id INTEGER, item_id INTEGER);
                 INSERT INTO loot_drops (map_seed, mob_type, timestamp) VALUES (7, 30034, 400000);",
            )
            .unwrap();
        }

        // Two escaped Pyyr fragments in the same instance (a reconnect artifact);
        // only the one whose end is nearest the chest drop should complete.
        let far_id;
        let near_id;
        {
            let mut db = CombatDatabase::open_writer(&combat_path).unwrap();
            let mut far = flawless_fight("Legacy Lair of Draconis", 30019, vec![]);
            far.map_seed = 7;
            far.killed = false;
            far.reached_zero = false;
            far.started_at = 1000;
            far.ended_at = 61_000;
            far_id = db.insert_fight(&far).unwrap();
            let mut near = flawless_fight("Legacy Lair of Draconis", 30019, vec![]);
            near.map_seed = 7;
            near.killed = false;
            near.reached_zero = false;
            near.started_at = 350_000;
            near.ended_at = 395_000;
            near_id = db.insert_fight(&near).unwrap();
        }

        let mut db = CombatDatabase::open_writer_with_loot(&combat_path, Some(&loot_path)).unwrap();
        finish_recurring_repairs(&mut db, Some(&loot_path));
        let killed_far: i64 = db
            .conn
            .query_row("SELECT killed FROM fights WHERE id = ?1", [far_id], |r| {
                r.get(0)
            })
            .unwrap();
        let killed_near: i64 = db
            .conn
            .query_row("SELECT killed FROM fights WHERE id = ?1", [near_id], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(
            killed_near, 1,
            "the fragment nearest the chest drop completes"
        );
        assert_eq!(killed_far, 0, "one chest drop completes only one fragment");
    }

    /// A boss completion Mark item id, or `None` when the game assets are not
    /// available in this environment (the Mark tests skip then, like the
    /// legacy-consensus migration test does).
    fn a_boss_mark_id() -> Option<i32> {
        let mgr = crate::assets::get_asset_manager();
        if let Some(dir) = crate::assets::find_assets_dir() {
            mgr.set_assets_dir(&dir);
        }
        let _ = mgr.try_load();
        mgr.boss_mark_item_ids().into_iter().min()
    }

    /// A loot DB holding one drop in `map_seed`, attributed to `mob_type` and
    /// carrying `item_ids`.
    fn write_loot_db_with_drop(
        path: &Path,
        map_seed: i32,
        mob_type: i32,
        timestamp: i64,
        item_ids: &[i32],
    ) {
        let conn = Connection::open(path).unwrap();
        conn.execute_batch(
            "CREATE TABLE loot_drops (
                 id INTEGER PRIMARY KEY, map_seed INTEGER, mob_type INTEGER, timestamp INTEGER);
             CREATE TABLE loot_items (drop_id INTEGER, item_id INTEGER);",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO loot_drops (id, map_seed, mob_type, timestamp) VALUES (1, ?1, ?2, ?3)",
            params![map_seed, mob_type, timestamp],
        )
        .unwrap();
        for item in item_ids {
            conn.execute(
                "INSERT INTO loot_items (drop_id, item_id) VALUES (1, ?1)",
                params![item],
            )
            .unwrap();
        }
    }

    fn killed_flag(db: &CombatDatabase, id: i64) -> i64 {
        db.conn
            .query_row("SELECT killed FROM fights WHERE id = ?1", [id], |r| {
                r.get(0)
            })
            .unwrap()
    }

    fn escaped_fight(dungeon: &str, boss_type: i32, map_seed: i32) -> CompletedFight {
        let mut fight = flawless_fight(dungeon, boss_type, vec![]);
        fight.map_seed = map_seed;
        fight.killed = false;
        fight.reached_zero = false;
        fight
    }

    /// The local player's stored end status, by name.
    fn participant_status(db: &CombatDatabase, fight_id: i64, name: &str) -> String {
        db.conn
            .query_row(
                "SELECT end_status FROM fight_participants WHERE fight_id = ?1 AND name = ?2",
                params![fight_id, name],
                |r| r.get(0),
            )
            .unwrap()
    }

    /// An escaped fight closed by a map change, so the local player is scored as
    /// having left it (`local_departing && !killed`) -- the shape a boss that bags
    /// without its death ever being observed leaves behind. An ally left too, and
    /// a third participant died.
    fn escaped_by_nexus_fight(dungeon: &str, boss_type: i32, map_seed: i32) -> CompletedFight {
        let mut fight = escaped_fight(dungeon, boss_type, map_seed);
        let mut me = flawless_part(10, "Me", 5_000, None, ParticipantEndStatus::Nexused);
        me.is_local = true;
        fight.participants = vec![
            me,
            flawless_part(11, "Ally", 4_000, None, ParticipantEndStatus::Nexused),
            flawless_part(
                12,
                "Fallen",
                3_000,
                None,
                ParticipantEndStatus::Died { grave_type: 0 },
            ),
        ];
        fight
    }

    /// The local row of a fight that a loot bag completed after it was written must
    /// not keep the nexus the unfinished state earned it: the bag proves the boss
    /// died in that instance, and the local player is only there to see it while
    /// they are still in the fight.
    #[test]
    fn a_loot_completed_fight_clears_the_local_nexus() {
        const BOSS: i32 = 40_166;
        let mut db = CombatDatabase::open_in_memory().unwrap();
        let mut fight = escaped_by_nexus_fight("Ice Citadel", BOSS, 7);
        fight.started_at = 350_000;
        fight.ended_at = 395_000;
        let id = db.insert_fight(&fight).unwrap();
        assert_eq!(participant_status(&db, id, "Me"), "nexused");

        assert_eq!(
            db.mark_boss_killed_by_loot(7, BOSS, 400_000).unwrap(),
            Some(FightSelection::Single(id))
        );

        assert_eq!(killed_flag(&db, id), 1, "the bag proves the kill");
        assert_eq!(
            participant_status(&db, id, "Me"),
            "present",
            "the local player was in the instance when the boss died"
        );
        // Only the local row: an ally can genuinely nexus out of a fight the group
        // still cleared, and a death is terminal either way.
        assert_eq!(participant_status(&db, id, "Ally"), "nexused");
        assert_eq!(participant_status(&db, id, "Fallen"), "died");
    }

    /// A fight completed by a path that does not touch its participants (a Legacy
    /// LoD chest bag, or a bag applied by a later session) is repaired when the
    /// deferred maintenance runs, so cards recorded before this repair existed are
    /// corrected too.
    #[test]
    fn deferred_repair_clears_a_local_nexus_on_a_completed_fight() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("combat_history.db");
        let id;
        {
            let mut db = CombatDatabase::open_writer(&path).unwrap();
            let mut completed = escaped_by_nexus_fight("Ice Citadel", 40_166, 7);
            completed.killed = true;
            id = db.insert_fight(&completed).unwrap();
            // A still-escaped fight keeps the departure it recorded.
            db.insert_fight(&escaped_by_nexus_fight("Ice Citadel", 40_166, 8))
                .unwrap();
        }

        let mut db = CombatDatabase::open_writer(&path).unwrap();
        assert_eq!(participant_status(&db, id, "Me"), "nexused");
        finish_recurring_repairs(&mut db, None);
        assert_eq!(
            participant_status(&db, id, "Me"),
            "present",
            "a completed fight cannot carry a departed local row"
        );
        assert_eq!(participant_status(&db, id, "Ally"), "nexused");
        let escaped_local: String = db
            .conn
            .query_row(
                "SELECT fp.end_status FROM fight_participants fp
                 JOIN fights f ON f.id = fp.fight_id
                 WHERE fp.is_local = 1 AND f.killed = 0",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            escaped_local, "nexused",
            "an escaped fight keeps the departure it recorded"
        );
        drop(db);

        // Idempotent: a second open changes nothing.
        let db = CombatDatabase::open_writer(&path).unwrap();
        assert_eq!(participant_status(&db, id, "Me"), "present");
    }

    #[test]
    fn mark_boss_killed_by_loot_completes_only_the_closest_escaped_fight() {
        // An Exaltation boss, so the completed card's awards can be reconciled.
        const FUNGAL_BOSS: i32 = 45712;
        let mut db = CombatDatabase::open_in_memory().unwrap();
        let mut far = escaped_fight("Fungal Cavern", FUNGAL_BOSS, 7);
        far.started_at = 1_000;
        far.ended_at = 61_000;
        let far_id = db.insert_fight(&far).unwrap();
        let mut near = escaped_fight("Fungal Cavern", FUNGAL_BOSS, 7);
        near.started_at = 350_000;
        near.ended_at = 395_000;
        let near_id = db.insert_fight(&near).unwrap();

        // The Mark proves the kill, and only the fragment nearest the bag is
        // completed so one Mark cannot become several kills. The completed card's
        // selection comes back so the caller can reconcile its awards.
        assert_eq!(
            db.mark_boss_killed_by_loot(7, FUNGAL_BOSS, 400_000)
                .unwrap(),
            Some(FightSelection::Single(near_id))
        );
        assert_eq!(killed_flag(&db, near_id), 1, "the closest fight completes");
        assert_eq!(
            killed_flag(&db, far_id),
            0,
            "the other fragment stays escaped"
        );

        // A different instance, a different boss, and a bag outside the window
        // all match nothing once the closest fight is scored.
        assert_eq!(
            db.mark_boss_killed_by_loot(8, FUNGAL_BOSS, 400_000)
                .unwrap(),
            None
        );
        assert_eq!(
            db.mark_boss_killed_by_loot(7, 12_345, 400_000).unwrap(),
            None
        );
        assert_eq!(
            db.mark_boss_killed_by_loot(7, FUNGAL_BOSS, 395_000 + LOOT_LINK_POST_MS + 1)
                .unwrap(),
            None
        );
        // An unknown instance or boss type is rejected outright.
        assert_eq!(
            db.mark_boss_killed_by_loot(0, FUNGAL_BOSS, 400_000)
                .unwrap(),
            None
        );
        assert_eq!(db.mark_boss_killed_by_loot(7, 0, 400_000).unwrap(), None);

        // The returned selection is what a caller needs to reconcile the
        // completed card: feeding it back stages the card's awards.
        let totals = db
            .reconcile_stat_awards_for_selections(&[FightSelection::Single(near_id)])
            .unwrap();
        assert!(
            totals.contains_key(&1),
            "the completed card reconciles for its own character"
        );
    }

    #[test]
    fn mark_boss_killed_by_loot_leaves_scored_fights_alone() {
        let boss = crate::assets::LEGACY_LOD_IVORY_BOSS;
        let mut db = CombatDatabase::open_in_memory().unwrap();
        // `flawless_fight` is already killed (seed 1, 1000..61000).
        let id = db
            .insert_fight(&flawless_fight("The Ivory Wyvern", boss, vec![]))
            .unwrap();
        assert_eq!(db.mark_boss_killed_by_loot(1, boss, 61_000).unwrap(), None);
        assert_eq!(killed_flag(&db, id), 1);
    }

    /// Ice Citadel's reported shape: Esben's own fight ends Escaped while Munin
    /// was killed, so the run card anchors on the escaped Esben and reads
    /// Escaped. A bag holding the Mark of Esben proves the main boss died and
    /// must flip the whole run card, not just add another killed phase.
    #[test]
    fn a_mark_proof_completes_the_escaped_main_boss_of_a_multi_phase_run() {
        const ESBEN: i32 = 40_166;
        const MUNIN: i32 = 40_177;
        let mut db = CombatDatabase::open_in_memory().unwrap();

        let mut esben = escaped_fight("Ice Citadel", ESBEN, 11);
        esben.boss_name = "Esben the Neurotic".to_string();
        esben.started_at = 1_000;
        esben.ended_at = 61_000;
        esben.encounter_id = Some("ice_citadel".to_string());
        esben.encounter_run_id = Some("ic-run".to_string());
        db.insert_fight(&esben).unwrap();

        let mut munin = escaped_fight("Ice Citadel", MUNIN, 11);
        munin.boss_name = "Munin".to_string();
        munin.killed = true;
        munin.started_at = 2_000;
        munin.ended_at = 10_000;
        munin.encounter_id = Some("ice_citadel".to_string());
        munin.encounter_run_id = Some("ic-run".to_string());
        db.insert_fight(&munin).unwrap();

        let card = db.list_fights(&FightQuery::default(), 10).unwrap();
        assert_eq!(card.len(), 1);
        assert_eq!(card[0].boss_object_type, ESBEN);
        assert!(
            !card[0].killed,
            "the escaped main-boss anchor starts Escaped"
        );

        // The bag lands between Munin's death and the map change.
        assert!(db
            .mark_boss_killed_by_loot(11, ESBEN, 55_000)
            .unwrap()
            .is_some());

        let card = db.list_fights(&FightQuery::default(), 10).unwrap();
        assert_eq!(card.len(), 1);
        assert_eq!(card[0].boss_object_type, ESBEN);
        assert!(card[0].killed, "the Mark completes the run card");
        assert_eq!(
            card[0]
                .killed_bosses
                .iter()
                .map(|(object_type, _)| *object_type)
                .collect::<Vec<_>>(),
            vec![ESBEN, MUNIN],
            "both the proven main boss and the killed phase are listed"
        );
        assert!(
            db.encounter_detail("ic-run").unwrap().unwrap().killed,
            "the detail view matches the card"
        );
    }

    /// The Head of Shaitan bags but drops no Mark, and the local player can leave
    /// the fight (nexus / disconnect) seconds before the party kills it: the fight
    /// then ends well before the bag, yet the bag proves the kill.
    #[test]
    fn bag_proves_kill_completes_a_fight_that_ended_before_the_bag() {
        const HEAD: i32 = 28058;
        let mut db = CombatDatabase::open_in_memory().unwrap();
        let mut left_early = escaped_fight("Lair of Shaitan", HEAD, 11);
        left_early.started_at = 1_000;
        left_early.ended_at = 61_000;
        let id = db.insert_fight(&left_early).unwrap();
        // An unrelated still-escaped fight in another instance stays escaped.
        let other = db
            .insert_fight(&escaped_fight("Lair of Shaitan", HEAD, 12))
            .unwrap();

        // The bag lands 25 s after the fight closed (it was still 25 s short of
        // the kill when the player left), which is well past `ended_at`.
        assert_eq!(
            db.mark_boss_killed_by_loot(11, HEAD, 86_000).unwrap(),
            Some(FightSelection::Single(id))
        );
        assert_eq!(killed_flag(&db, id), 1, "the bag proves the kill");
        assert_eq!(killed_flag(&db, other), 0, "another instance is untouched");

        // Idempotent: a second bag of the same kill completes nothing more.
        assert_eq!(db.mark_boss_killed_by_loot(11, HEAD, 86_002).unwrap(), None);
    }

    /// The open-time repair also trusts a mark-less guaranteed bag: a Shaitan fight
    /// already stored as Escaped is completed from the Head's bag in the loot DB.
    /// Needs no game assets, since the boss list is curated in the registry.
    #[test]
    fn bag_proves_kill_repairs_the_escaped_boss_after_deferred_repair() {
        const HEAD: i32 = 28058;
        let temp = tempfile::tempdir().unwrap();
        let combat_path = temp.path().join("combat_history.db");
        let loot_path = temp.path().join("loot_history.db");
        // The bag carries an ordinary drop, not a Mark: a Mark is not the proof.
        write_loot_db_with_drop(&loot_path, 11, HEAD, 86_000, &[17]);

        let hit_id;
        {
            let mut db = CombatDatabase::open_writer(&combat_path).unwrap();
            let mut left_early = escaped_fight("Lair of Shaitan", HEAD, 11);
            left_early.started_at = 1_000;
            left_early.ended_at = 61_000;
            hit_id = db.insert_fight(&left_early).unwrap();
            // A same-type escaped fight in another instance must stay escaped.
            db.insert_fight(&escaped_fight("Lair of Shaitan", HEAD, 99))
                .unwrap();
            assert_eq!(killed_flag(&db, hit_id), 0);
        }

        let mut db = CombatDatabase::open_writer_with_loot(&combat_path, Some(&loot_path)).unwrap();
        assert_eq!(killed_flag(&db, hit_id), 0);
        finish_recurring_repairs(&mut db, Some(&loot_path));
        assert_eq!(
            killed_flag(&db, hit_id),
            1,
            "the Head's bag completes its fight"
        );
        let killed_in_other_instance: i64 = db
            .conn
            .query_row("SELECT killed FROM fights WHERE map_seed = 99", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(killed_in_other_instance, 0, "another instance is untouched");
    }

    /// A bag attributed to a boss proves that boss died even without a Mark: a bag
    /// only spawns where its dropper died, and the loot tracker pins it to the
    /// entity the local player hit that left the map nearest the bag. A boss killed
    /// out of sight is stored Escaped (its removal reads as "left view"), which is
    /// the case this repairs.
    #[test]
    fn a_boss_attributed_bag_completes_its_escaped_fight_after_deferred_repair() {
        // Ice Citadel's Esben-style shape, with the Realm's Crystal Worm Father: a
        // catalogued MINIBOSS whose bag holds no Mark.
        const CWF: i32 = 22_138;
        let mgr = crate::assets::get_asset_manager();
        if let Some(dir) = crate::assets::find_assets_dir() {
            mgr.set_assets_dir(&dir);
        }
        let _ = mgr.try_load();
        if !mgr.bag_attribution_proves_kill(CWF) {
            eprintln!("skipping: game assets not available");
            return;
        }
        // A crate is not a boss, so its own bag proves nothing (its loot is what
        // the local player took from it, not a death).
        assert!(
            !mgr.bag_attribution_proves_kill(34_599),
            "a crate proves nothing"
        );

        let temp = tempfile::tempdir().unwrap();
        let combat_path = temp.path().join("combat_history.db");
        let loot_path = temp.path().join("loot_history.db");
        // The bag carries an ordinary potion, never a Mark.
        write_loot_db_with_drop(&loot_path, 7, CWF, 45_000, &[2_593]);

        let hit_id;
        {
            let mut db = CombatDatabase::open_writer(&combat_path).unwrap();
            let mut escaped = escaped_fight("Realm", CWF, 7);
            escaped.started_at = 1_000;
            escaped.ended_at = 61_000;
            hit_id = db.insert_fight(&escaped).unwrap();
            // A same-type escaped fight in another instance must stay escaped.
            db.insert_fight(&escaped_fight("Realm", CWF, 99)).unwrap();
            assert_eq!(killed_flag(&db, hit_id), 0);
        }

        let mut db = CombatDatabase::open_writer_with_loot(&combat_path, Some(&loot_path)).unwrap();
        assert_eq!(killed_flag(&db, hit_id), 0);
        finish_recurring_repairs(&mut db, Some(&loot_path));
        assert_eq!(
            killed_flag(&db, hit_id),
            1,
            "the boss's own bag completes its fight"
        );
        let killed_in_other_instance: i64 = db
            .conn
            .query_row("SELECT killed FROM fights WHERE map_seed = 99", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(killed_in_other_instance, 0, "another instance is untouched");
    }

    #[test]
    fn mark_loot_completes_the_escaped_boss_after_deferred_repair() {
        let Some(mark) = a_boss_mark_id() else {
            eprintln!("skipping: game assets not available");
            return;
        };
        let boss = crate::assets::LEGACY_LOD_IVORY_BOSS;
        let temp = tempfile::tempdir().unwrap();
        let combat_path = temp.path().join("combat_history.db");
        let loot_path = temp.path().join("loot_history.db");
        write_loot_db_with_drop(&loot_path, 7, boss, 65_000, &[mark]);

        let hit_id;
        {
            let mut db = CombatDatabase::open_writer(&combat_path).unwrap();
            hit_id = db
                .insert_fight(&escaped_fight("The Ivory Wyvern", boss, 7))
                .unwrap();
            // A same-type escaped fight in another instance must stay escaped.
            db.insert_fight(&escaped_fight("The Ivory Wyvern", boss, 99))
                .unwrap();
            assert_eq!(killed_flag(&db, hit_id), 0);
        }

        // Deferred maintenance repairs the run the Mark proves was
        // killed, and only that run.
        let mut db = CombatDatabase::open_writer_with_loot(&combat_path, Some(&loot_path)).unwrap();
        assert_eq!(killed_flag(&db, hit_id), 0);
        finish_recurring_repairs(&mut db, Some(&loot_path));
        assert_eq!(killed_flag(&db, hit_id), 1, "the Mark completes its boss");
        let killed_in_other_instance: i64 = db
            .conn
            .query_row("SELECT killed FROM fights WHERE map_seed = 99", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(killed_in_other_instance, 0, "another instance is untouched");
        let completed: i64 = db
            .conn
            .query_row("SELECT COUNT(*) FROM fights WHERE killed = 1", [], |r| {
                r.get(0)
            })
            .unwrap();
        drop(db);

        // Idempotent: re-opening changes nothing further.
        let db = CombatDatabase::open_writer_with_loot(&combat_path, Some(&loot_path)).unwrap();
        let still_completed: i64 = db
            .conn
            .query_row("SELECT COUNT(*) FROM fights WHERE killed = 1", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(still_completed, completed);
    }

    #[test]
    fn loot_kill_proofs_ignore_a_non_boss_bag_and_an_unreadable_db() {
        let Some(mark) = a_boss_mark_id() else {
            eprintln!("skipping: game assets not available");
            return;
        };
        let boss = crate::assets::LEGACY_LOD_IVORY_BOSS;
        let temp = tempfile::tempdir().unwrap();
        let combat_path = temp.path().join("combat_history.db");

        let escaped_id;
        {
            let mut db = CombatDatabase::open_writer(&combat_path).unwrap();
            escaped_id = db
                .insert_fight(&escaped_fight("The Ivory Wyvern", boss, 7))
                .unwrap();
        }

        // No loot DB at all: nothing to correlate against.
        let db = CombatDatabase::open_writer_with_loot(&combat_path, None).unwrap();
        assert_eq!(killed_flag(&db, escaped_id), 0);
        drop(db);

        // A bag attributed to a mob that is not a boss cannot prove any boss died,
        // Mark or not: the bag is pinned to whatever dropped it.
        const NOT_A_BOSS: i32 = 53_007;
        let no_mark_path = temp.path().join("no_mark.db");
        write_loot_db_with_drop(&no_mark_path, 7, NOT_A_BOSS, 65_000, &[mark]);
        let db = CombatDatabase::open_writer_with_loot(&combat_path, Some(&no_mark_path)).unwrap();
        assert_eq!(killed_flag(&db, escaped_id), 0);
        drop(db);

        // A loot DB with no `loot_items` table is a best-effort no-op, not a
        // failure: the open succeeds and the fight stays escaped.
        let unreadable_path = temp.path().join("no_items_table.db");
        {
            let conn = Connection::open(&unreadable_path).unwrap();
            conn.execute_batch(
                "CREATE TABLE loot_drops (
                     id INTEGER PRIMARY KEY, map_seed INTEGER, mob_type INTEGER, timestamp INTEGER);",
            )
            .unwrap();
        }
        let db =
            CombatDatabase::open_writer_with_loot(&combat_path, Some(&unreadable_path)).unwrap();
        assert_eq!(killed_flag(&db, escaped_id), 0);
    }

    #[test]
    fn ivory_wyvern_completes_preceding_grouped_lair_run() {
        let mut db = CombatDatabase::open_in_memory().unwrap();
        // Two escaped dragons sharing one grouped Lair run.
        let mut d1 = flawless_fight("Legacy Lair of Draconis", 30019, vec![]);
        d1.map_seed = 7;
        d1.local_char_id = 3;
        d1.killed = false;
        d1.reached_zero = false;
        d1.started_at = 1000;
        d1.ended_at = 60_000;
        d1.encounter_id = Some("dungeon_run".into());
        d1.encounter_run_id = Some("run-lair".into());
        let id1 = db.insert_fight(&d1).unwrap();
        let mut d2 = flawless_fight("Legacy Lair of Draconis", 29978, vec![]);
        d2.map_seed = 7;
        d2.local_char_id = 3;
        d2.killed = false;
        d2.reached_zero = false;
        d2.started_at = 60_000;
        d2.ended_at = 120_000;
        d2.encounter_id = Some("dungeon_run".into());
        d2.encounter_run_id = Some("run-lair".into());
        let id2 = db.insert_fight(&d2).unwrap();

        // The Ivory fight that follows proves all four dragons were defeated.
        let mut ivory = flawless_fight("The Ivory Wyvern", 30026, vec![]);
        ivory.map_seed = 8;
        ivory.local_char_id = 3;
        ivory.started_at = 150_000;
        ivory.ended_at = 200_000;
        db.insert_fight(&ivory).unwrap();

        for id in [id1, id2] {
            let killed: i64 = db
                .conn
                .query_row("SELECT killed FROM fights WHERE id = ?1", [id], |r| {
                    r.get(0)
                })
                .unwrap();
            assert_eq!(killed, 1, "every recorded dragon in the run completes");
        }
    }

    #[test]
    fn ivory_backfill_completes_after_deferred_repair_and_isolates_by_character() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("combat_history.db");
        {
            let mut db = CombatDatabase::open_writer(&path).unwrap();
            // Ivory recorded before its Lair dragon finalized: the live hook finds
            // nothing yet, so completion must come from the on-open backfill.
            let mut ivory = flawless_fight("The Ivory Wyvern", 30026, vec![]);
            ivory.map_seed = 8;
            ivory.local_char_id = 3;
            ivory.started_at = 150_000;
            ivory.ended_at = 200_000;
            db.insert_fight(&ivory).unwrap();
            let mut dragon = flawless_fight("Legacy Lair of Draconis", 30019, vec![]);
            dragon.map_seed = 7;
            dragon.local_char_id = 3;
            dragon.killed = false;
            dragon.reached_zero = false;
            dragon.started_at = 1000;
            dragon.ended_at = 60_000;
            db.insert_fight(&dragon).unwrap();
            // A different character's escaped Lair dragon with no Ivory follow-up.
            let mut other = flawless_fight("Legacy Lair of Draconis", 30019, vec![]);
            other.map_seed = 9;
            other.local_char_id = 4;
            other.killed = false;
            other.reached_zero = false;
            other.started_at = 1000;
            other.ended_at = 60_000;
            db.insert_fight(&other).unwrap();

            let live: i64 = db
                .conn
                .query_row("SELECT killed FROM fights WHERE map_seed = 7", [], |r| {
                    r.get(0)
                })
                .unwrap();
            assert_eq!(
                live, 0,
                "live hook cannot complete a dragon inserted after its Ivory"
            );
        }
        let mut db = CombatDatabase::open_writer(&path).unwrap();
        finish_recurring_repairs(&mut db, None);
        let cleared: i64 = db
            .conn
            .query_row("SELECT killed FROM fights WHERE map_seed = 7", [], |r| {
                r.get(0)
            })
            .unwrap();
        let untouched: i64 = db
            .conn
            .query_row("SELECT killed FROM fights WHERE map_seed = 9", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(
            cleared, 1,
            "deferred backfill completes the character's Lair run"
        );
        assert_eq!(
            untouched, 0,
            "another character's Lair run is not completed"
        );
    }

    #[test]
    fn ivory_ignores_lair_run_outside_followup_window() {
        let mut db = CombatDatabase::open_in_memory().unwrap();
        let mut stale = flawless_fight("Legacy Lair of Draconis", 30019, vec![]);
        stale.map_seed = 7;
        stale.local_char_id = 3;
        stale.killed = false;
        stale.reached_zero = false;
        stale.started_at = 1000;
        stale.ended_at = 100_000;
        db.insert_fight(&stale).unwrap();
        // An Ivory fight 25 minutes later is beyond the follow-up window.
        let mut ivory = flawless_fight("The Ivory Wyvern", 30026, vec![]);
        ivory.local_char_id = 3;
        ivory.started_at = 100_000 + 25 * 60 * 1000;
        ivory.ended_at = ivory.started_at + 40_000;
        db.insert_fight(&ivory).unwrap();
        let killed: i64 = db
            .conn
            .query_row("SELECT killed FROM fights WHERE map_seed = 7", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(
            killed, 0,
            "a distant Ivory fight does not complete an earlier Lair run"
        );
    }

    #[test]
    fn ivory_seed_fallback_ignores_recycled_seed_far_in_time() {
        let mut db = CombatDatabase::open_in_memory().unwrap();
        // An old ungrouped instance reusing seed 7, long before the Ivory fight.
        let mut old = flawless_fight("Legacy Lair of Draconis", 30019, vec![]);
        old.map_seed = 7;
        old.local_char_id = 3;
        old.killed = false;
        old.reached_zero = false;
        old.started_at = 0;
        old.ended_at = 50_000;
        let old_id = db.insert_fight(&old).unwrap();
        // A recent ungrouped instance reusing seed 7, right before the Ivory fight.
        let mut recent = flawless_fight("Legacy Lair of Draconis", 29978, vec![]);
        recent.map_seed = 7;
        recent.local_char_id = 3;
        recent.killed = false;
        recent.reached_zero = false;
        recent.started_at = 10_000_000;
        recent.ended_at = 10_060_000;
        let recent_id = db.insert_fight(&recent).unwrap();
        let mut ivory = flawless_fight("The Ivory Wyvern", 30026, vec![]);
        ivory.local_char_id = 3;
        ivory.started_at = 10_100_000;
        ivory.ended_at = 10_140_000;
        db.insert_fight(&ivory).unwrap();

        let k_recent: i64 = db
            .conn
            .query_row(
                "SELECT killed FROM fights WHERE id = ?1",
                [recent_id],
                |r| r.get(0),
            )
            .unwrap();
        let k_old: i64 = db
            .conn
            .query_row("SELECT killed FROM fights WHERE id = ?1", [old_id], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(k_recent, 1, "the instance the Ivory followed completes");
        assert_eq!(
            k_old, 0,
            "a far-earlier instance reusing the seed is untouched"
        );
    }

    #[test]
    fn ivory_skips_inference_for_unknown_character() {
        let mut db = CombatDatabase::open_in_memory().unwrap();
        let mut dragon = flawless_fight("Legacy Lair of Draconis", 30019, vec![]);
        dragon.map_seed = 7;
        dragon.local_char_id = 0;
        dragon.killed = false;
        dragon.reached_zero = false;
        dragon.started_at = 1000;
        dragon.ended_at = 60_000;
        let id = db.insert_fight(&dragon).unwrap();
        let mut ivory = flawless_fight("The Ivory Wyvern", 30026, vec![]);
        ivory.local_char_id = 0;
        ivory.started_at = 150_000;
        ivory.ended_at = 200_000;
        db.insert_fight(&ivory).unwrap();
        let killed: i64 = db
            .conn
            .query_row("SELECT killed FROM fights WHERE id = ?1", [id], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(
            killed, 0,
            "unknown character identity blocks cross-player inference"
        );
    }

    #[test]
    fn lod_completion_noops_without_paired_loot_db() {
        let temp = tempfile::tempdir().unwrap();
        let combat_path = temp.path().join("combat_history.db");
        {
            let mut db = CombatDatabase::open_writer(&combat_path).unwrap();
            let mut dragon = flawless_fight("Legacy Lair of Draconis", 30019, vec![]);
            dragon.map_seed = 7;
            dragon.killed = false;
            dragon.reached_zero = false;
            db.insert_fight(&dragon).unwrap();
        }
        // A maintenance writer with no loot path leaves the escaped dragon as-is
        // so a later paired open can still repair it.
        let db = CombatDatabase::open_writer(&combat_path).unwrap();
        let killed: i64 = db
            .conn
            .query_row("SELECT killed FROM fights WHERE map_seed = 7", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(
            killed, 0,
            "loot-dependent completion is a no-op without a loot DB"
        );
    }

    #[test]
    fn loot_bag_latches_escaped_towering_perfection_run_completed() {
        let mut db = CombatDatabase::open_in_memory().unwrap();
        // Two escaped segment fights (Lower + Upper Imperfection) grouped in one
        // Towering Perfection realm run; the core (47909) was never seen dying.
        for otype in [47916, 47917] {
            let mut seg = flawless_fight(
                "Realm",
                otype,
                vec![flawless_part(
                    600,
                    "Alice",
                    40_000,
                    None,
                    ParticipantEndStatus::Present,
                )],
            );
            seg.killed = false;
            seg.encounter_id = Some("towering_perfection".to_string());
            seg.encounter_run_id = Some("tp-run".to_string());
            db.insert_fight(&seg).unwrap();
        }
        let run_killed = |db: &CombatDatabase| -> i64 {
            db.conn
                .query_row(
                    "SELECT killed FROM encounter_runs WHERE run_id = 'tp-run'",
                    [],
                    |r| r.get(0),
                )
                .unwrap()
        };
        // Card view reflects the run status, not just the raw column.
        let card_killed = |db: &CombatDatabase| -> bool {
            let cards = db.list_fights(&FightQuery::default(), 50).unwrap();
            assert_eq!(cards.len(), 1, "the two segments fold into one card");
            cards[0].killed
        };
        assert_eq!(run_killed(&db), 0, "run starts escaped");
        assert!(!card_killed(&db), "card starts Escaped");

        // A bag from the core (same instance seed) latches the card Completed,
        // and reports the run it completed so the caller can reconcile awards
        // and refresh an open Combat History view.
        assert_eq!(
            db.mark_encounter_killed_by_loot(1, "towering_perfection")
                .unwrap(),
            vec![FightSelection::Encounter("tp-run".to_string())]
        );
        assert_eq!(run_killed(&db), 1, "core bag completes the run");
        assert!(card_killed(&db), "card now shows Completed");
        assert!(
            db.encounter_detail("tp-run").unwrap().unwrap().killed,
            "detail view shows Completed too",
        );

        // A bag from a different instance seed never touches this run.
        let mut db2 = CombatDatabase::open_in_memory().unwrap();
        let mut seg = flawless_fight("Realm", 47916, vec![]);
        seg.killed = false;
        seg.map_seed = 5;
        seg.encounter_id = Some("towering_perfection".to_string());
        seg.encounter_run_id = Some("tp-run-2".to_string());
        db2.insert_fight(&seg).unwrap();
        assert_eq!(
            db2.mark_encounter_killed_by_loot(1, "towering_perfection")
                .unwrap(),
            Vec::<FightSelection>::new(),
            "a different instance seed completes nothing"
        );
        let killed: i64 = db2
            .conn
            .query_row(
                "SELECT killed FROM encounter_runs WHERE run_id = 'tp-run-2'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(killed, 0, "wrong instance seed leaves the run escaped");
    }

    #[test]
    fn moonlight_village_clears_when_the_dancers_die_even_if_umi_escapes() {
        let mut db = CombatDatabase::open_in_memory().unwrap();
        // The three dancers are cleared, then the optional secret boss Kitsune
        // Umi is engaged and escaped when the group leaves: the card must stay
        // Completed because the dungeon is scored on the dance alone.
        let mut run = |object_type: i32, start: i64, end: i64, killed: bool| {
            let mut f = flawless_fight("Moonlight Village", object_type, vec![]);
            f.started_at = start;
            f.ended_at = end;
            f.killed = killed;
            f.encounter_id = Some("dungeon_run".to_string());
            f.encounter_run_id = Some("mv-umi".to_string());
            db.insert_fight(&f).unwrap();
        };
        run(20450, 1_000, 10_000, true); // Sage Genji
        run(20451, 11_000, 20_000, true); // Dancer Miko
        run(20452, 21_000, 30_000, true); // Drummer Kaguya
        run(20493, 40_000, 50_000, false); // Kitsune Umi, escaped

        let card = &db.list_fights(&FightQuery::default(), 50).unwrap()[0];
        assert_eq!(
            card.boss_object_type, 20452,
            "the dance's final dancer headlines the run, never Umi"
        );
        assert!(card.killed, "escaping Umi keeps the card Completed");
        assert!(
            db.encounter_detail("mv-umi").unwrap().unwrap().killed,
            "the Fight Card agrees with the list card",
        );
        assert_eq!(
            db.encounter_detail("mv-umi")
                .unwrap()
                .unwrap()
                .anchor_object_type,
            20452,
            "the Fight Card marks the final dancer as its main boss",
        );

        // A dance abandoned after two dancers stays Escaped: the dancers floor
        // invulnerable, so only a full clear counts.
        for (object_type, killed) in [(20450, true), (20451, true), (20452, false)] {
            let mut f = flawless_fight("Moonlight Village", object_type, vec![]);
            f.killed = killed;
            f.encounter_id = Some("dungeon_run".to_string());
            f.encounter_run_id = Some("mv-partial".to_string());
            db.insert_fight(&f).unwrap();
        }
        let cards = db.list_fights(&FightQuery::default(), 50).unwrap();
        let partial_card = cards
            .iter()
            .find(|c| c.encounter_run_id.as_deref() == Some("mv-partial"))
            .expect("partial run card");
        assert!(!partial_card.killed, "an unfinished dance stays Escaped");
        assert!(!db.encounter_detail("mv-partial").unwrap().unwrap().killed);
    }

    #[test]
    fn flawless_marker_clear_when_every_finisher_took_damage_or_left() {
        let mut db = CombatDatabase::open_in_memory().unwrap();
        db.insert_fight(&flawless_fight(
            "Fungal Cavern",
            45712,
            vec![
                // No damage taken but died -> did not finish.
                flawless_part(
                    600,
                    "Alice",
                    40_000,
                    None,
                    ParticipantEndStatus::Died { grave_type: 0 },
                ),
                // Finished with no damage taken but only trivial damage (< 5%).
                flawless_part(601, "Bob", 1_000, None, ParticipantEndStatus::Present),
                // Finished and heavy damage but took damage.
                flawless_part(
                    602,
                    "Carol",
                    40_000,
                    Some(10),
                    ParticipantEndStatus::Present,
                ),
            ],
        ))
        .unwrap();
        let list = db.list_fights(&FightQuery::default(), 50).unwrap();
        assert_eq!(list.len(), 1);
        assert!(!list[0].flawless);
    }

    #[test]
    fn flawless_marker_skipped_for_legacy_rows_without_damage_taken() {
        // A qualifying Exaltation roster whose damage-taken is entirely NULL
        // (legacy, pre-feature) must not be read as a factual zero taken.
        let mut db = CombatDatabase::open_in_memory().unwrap();
        db.insert_fight(&flawless_fight(
            "Fungal Cavern",
            45712,
            vec![
                flawless_part(600, "Alice", 40_000, None, ParticipantEndStatus::Present),
                flawless_part(601, "Bob", 40_000, None, ParticipantEndStatus::Present),
            ],
        ))
        .unwrap();
        let list = db.list_fights(&FightQuery::default(), 50).unwrap();
        assert_eq!(list.len(), 1);
        assert!(
            !list[0].flawless,
            "legacy all-NULL taken must not flag flawless"
        );
    }

    #[test]
    fn flawless_marker_only_for_exaltation_group() {
        // Same qualifying roster in a non-Exaltation dungeon stays unmarked.
        let mut db = CombatDatabase::open_in_memory().unwrap();
        db.insert_fight(&flawless_fight(
            "Nowhere Test Map",
            999_999,
            vec![flawless_part(
                600,
                "Alice",
                40_000,
                None,
                ParticipantEndStatus::Present,
            )],
        ))
        .unwrap();
        let list = db.list_fights(&FightQuery::default(), 50).unwrap();
        assert_eq!(list.len(), 1);
        assert!(
            !list[0].flawless,
            "non-Exaltation cards never get the marker"
        );
    }

    #[test]
    fn insert_and_read_back() {
        let mut db = CombatDatabase::open_in_memory().unwrap();
        let id = db.insert_fight(&sample_fight()).unwrap();
        assert!(id > 0);
        assert_eq!(db.fight_count().unwrap(), 1);

        let fights = db.recent_fights(10).unwrap();
        assert_eq!(fights.len(), 1);
        let f = &fights[0];
        assert_eq!(f.dungeon, "Mad Lab");
        assert_eq!(f.boss_name, "Dr Terrible");
        assert!(f.killed);
        assert_eq!(f.duration_ms(), 60_000);
        assert_eq!(f.participants.len(), 2);
        // Sorted by damage descending.
        assert_eq!(f.participants[0].name, "Alice");
        assert_eq!(f.participants[0].damage, 200_000);
        // Per-slot equipment enchants round-trip.
        assert_eq!(f.participants[0].equipment_enchants[0], vec![10]);
        assert_eq!(f.participants[0].equipment_enchants[1], Vec::<u16>::new());
        assert_eq!(f.participants[0].equipment_enchants[2], vec![20, 21]);
        // Skin id and dye textures round-trip.
        assert_eq!(f.participants[0].skin_id, 5678);
        assert_eq!(f.participants[0].tex1, 0x0100_00ff);
        assert_eq!(f.participants[0].tex2, 0x0100_ff00);
        // Pet round-trips; the local player has none.
        let pet = f.participants[0].pet.as_ref().expect("Alice pet persisted");
        assert_eq!(pet.pet_type, 1234);
        assert_eq!(pet.abilities, vec![404, 407]);
        assert!(f.participants[1].pet.is_none());
        assert_eq!(f.participants[1].skin_id, 0);
        assert_eq!(f.participants[1].tex1, 0);
        assert_eq!(
            f.participants[1].equipment_enchants,
            <[Vec<u16>; 4]>::default()
        );
        assert_eq!(f.participants[1].provenance, DamageProvenance::SelfPending);
        assert!(f.participants[1].is_local);
        // End status (death / nexus) round-trips, including the grave type.
        assert_eq!(
            f.participants[0].end_status,
            ParticipantEndStatus::Died { grave_type: 1830 }
        );
        assert_eq!(f.participants[1].end_status, ParticipantEndStatus::Nexused);
    }

    #[test]
    fn close_calls_round_trip_and_sum_across_phases() {
        let mut db = CombatDatabase::open_in_memory().unwrap();
        let mut cf = sample_fight();
        cf.local_close_calls = 3;
        db.insert_fight(&cf).unwrap();
        let f = &db.recent_fights(10).unwrap()[0];
        assert_eq!(f.local_close_calls, 3);
        // The standalone summary carries the same value.
        let s = &db.list_fights(&FightQuery::default(), 10).unwrap()[0];
        assert_eq!(s.local_close_calls, 3);

        // A grouped run sums close calls across its phases.
        let mut p1 = phase_fight(45217, "Argus", "run-cc", 1_000, true);
        p1.local_close_calls = 2;
        let mut p2 = phase_fight(45231, "Malus", "run-cc", 80_000, true);
        p2.local_close_calls = 4;
        db.insert_fight(&p1).unwrap();
        db.insert_fight(&p2).unwrap();
        let enc = db.encounter_detail("run-cc").unwrap().expect("encounter");
        assert_eq!(enc.total_close_calls(), 6);
        let group = db
            .list_fights(&FightQuery::default(), 10)
            .unwrap()
            .into_iter()
            .find(|s| s.encounter_run_id.as_deref() == Some("run-cc"))
            .expect("grouped summary");
        assert_eq!(group.local_close_calls, 6);
    }

    #[test]
    fn guarded_damage_round_trips() {
        let mut db = CombatDatabase::open_in_memory().unwrap();
        let mut fight = sample_fight();
        fight.participants[0].guarded_damage = Some(12_345);
        fight.participants[0].guarded_hits = Some(7);
        // Second participant left as None to model a row with no guarded data.
        db.insert_fight(&fight).unwrap();

        let fights = db.recent_fights(10).unwrap();
        let p = &fights[0].participants;
        assert_eq!(p[0].guarded_damage, Some(12_345));
        assert_eq!(p[0].guarded_hits, Some(7));
        assert_eq!(p[1].guarded_damage, None);
        assert_eq!(p[1].guarded_hits, None);
    }

    #[test]
    fn damage_blocked_round_trips() {
        let mut db = CombatDatabase::open_in_memory().unwrap();
        let mut fight = sample_fight();
        fight.participants[0].damage_blocked = Some(9_876);
        // Second participant left as None to model a remote / pre-feature row.
        db.insert_fight(&fight).unwrap();

        let fights = db.recent_fights(10).unwrap();
        let p = &fights[0].participants;
        assert_eq!(p[0].damage_blocked, Some(9_876));
        assert_eq!(p[1].damage_blocked, None);
    }

    #[test]
    fn v1_to_v2_migration_backfills_char_id() {
        // Build a v1-schema database with one fight row (no local_char_id column).
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            r#"
            CREATE TABLE fights (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                started_at INTEGER NOT NULL,
                ended_at INTEGER NOT NULL,
                dungeon TEXT NOT NULL,
                map_seed INTEGER NOT NULL,
                boss_object_type INTEGER NOT NULL,
                boss_name TEXT NOT NULL,
                boss_max_hp INTEGER NOT NULL,
                boss_start_hp INTEGER NOT NULL,
                local_object_id INTEGER NOT NULL,
                killed INTEGER NOT NULL
            );
            CREATE TABLE fight_participants (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                fight_id INTEGER NOT NULL,
                object_id INTEGER NOT NULL,
                object_type INTEGER NOT NULL,
                name TEXT NOT NULL,
                equip0 INTEGER NOT NULL, equip1 INTEGER NOT NULL,
                equip2 INTEGER NOT NULL, equip3 INTEGER NOT NULL,
                damage INTEGER NOT NULL, hits INTEGER NOT NULL,
                is_local INTEGER NOT NULL, provenance TEXT NOT NULL
            );
            INSERT INTO fights
              (started_at, ended_at, dungeon, map_seed, boss_object_type, boss_name,
               boss_max_hp, boss_start_hp, local_object_id, killed)
              VALUES (1, 2, 'Old Lab', 7, 100, 'Legacy Boss', 500, 500, 9, 1);
            PRAGMA user_version = 1;
            "#,
        )
        .unwrap();

        let mut db = CombatDatabase {
            conn,
            loot_reader: None,
            boss_mark_ids_json: None,
        };
        db.initialize(None).unwrap();
        finish_recurring_repairs(&mut db, None);

        let version: i32 = db
            .conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(version, SCHEMA_VERSION);

        let fights = db.recent_fights(10).unwrap();
        assert_eq!(fights.len(), 1);
        assert_eq!(fights[0].local_char_id, 0);
        assert_eq!(fights[0].boss_name, "Legacy Boss");
    }

    #[test]
    fn regroup_realm_encounters_folds_historical_pentaract() {
        // Five Pentaract Tower fights recorded standalone (pre-realm-grouping)
        // in one realm visit must fold into a single encounter card, and a card
        // completes because a tower was killed.
        let mut db = CombatDatabase::open_in_memory().unwrap();
        db.conn
            .execute_batch(
                r#"
                INSERT INTO fights
                  (started_at, ended_at, dungeon, map_seed, boss_object_type, boss_name,
                   boss_max_hp, boss_start_hp, local_object_id, local_char_id, killed,
                   encounter_id, encounter_run_id, boss_group)
                  VALUES
                  (100, 108, 'Realm', 555, 22018, 'Pentaract Tower', 10, 10, 9, 42, 1, NULL, NULL, 'adept_encounter'),
                  (101, 109, 'Realm', 555, 22018, 'Pentaract Tower', 10, 10, 9, 42, 1, NULL, NULL, 'adept_encounter'),
                  (102, 110, 'Realm', 555, 22018, 'Pentaract Tower', 10, 10, 9, 42, 1, NULL, NULL, 'adept_encounter'),
                  (103, 111, 'Realm', 555, 22018, 'Pentaract Tower', 10, 10, 9, 42, 1, NULL, NULL, 'adept_encounter'),
                  (104, 112, 'Realm', 555, 22018, 'Pentaract Tower', 10, 10, 9, 42, 1, NULL, NULL, 'adept_encounter');
                "#,
            )
            .unwrap();

        db.regroup_realm_encounters().unwrap();

        // All five share one encounter run.
        let distinct_runs: i64 = db
            .conn
            .query_row(
                "SELECT COUNT(DISTINCT encounter_run_id) FROM fights WHERE boss_object_type = 22018",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(distinct_runs, 1, "all towers must share one run");

        let nulls: i64 = db
            .conn
            .query_row(
                "SELECT COUNT(*) FROM fights WHERE encounter_run_id IS NULL",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(nulls, 0, "no tower left standalone");

        // One grouped card, titled "Pentaract" and marked killed.
        let summaries = db
            .encounter_summaries(
                &FightQuery::default(),
                10,
                None,
                &db.display_variants().unwrap(),
            )
            .unwrap();
        assert_eq!(summaries.len(), 1);
        assert_eq!(summaries[0].boss_name, "Pentaract");
        assert_eq!(summaries[0].phase_count, 5);
        assert!(
            summaries[0].killed,
            "card completes when a tower was killed"
        );
    }

    #[test]
    fn towering_perfection_card_always_headlines_on_core() {
        // A Towering Perfection run where only the escaping segments (Lower /
        // Upper Imperfection + a Toppled Cube) took damage and the core (47909)
        // never appeared as a phase must still show the core's name and picture.
        let mut db = CombatDatabase::open_in_memory().unwrap();
        db.conn
            .execute_batch(
                r#"
                INSERT INTO fights
                  (started_at, ended_at, dungeon, map_seed, boss_object_type, boss_name,
                   boss_max_hp, boss_start_hp, local_object_id, local_char_id, killed,
                   encounter_id, encounter_run_id, boss_group)
                  VALUES
                  (100, 108, 'Realm', 777, 47916, 'Lower Imperfection', 10, 10, 9, 42, 0, NULL, NULL, 'adept_encounter'),
                  (101, 109, 'Realm', 777, 47917, 'Upper Imperfection', 10, 10, 9, 42, 0, NULL, NULL, 'adept_encounter'),
                  (102, 110, 'Realm', 777, 47914, 'Toppled Green Cube', 10, 10, 9, 42, 0, NULL, NULL, 'adept_encounter');
                "#,
            )
            .unwrap();

        db.regroup_realm_encounters().unwrap();

        let summaries = db
            .encounter_summaries(
                &FightQuery::default(),
                10,
                None,
                &db.display_variants().unwrap(),
            )
            .unwrap();
        assert_eq!(summaries.len(), 1, "segments fold into one card");
        let card = &summaries[0];
        assert_eq!(
            card.boss_name, "Towering Perfection",
            "name is always the core"
        );
        assert_eq!(card.boss_object_type, 47909, "picture is always the core");
        assert_eq!(
            card.killed_bosses,
            vec![(47909, "Towering Perfection".to_string())],
            "subtitle is only the headline boss, never the segment names",
        );
    }

    #[test]
    fn regroup_folds_toppled_cubes_into_existing_towering_run() {
        // Toppled Cubes were curated into the Towering Perfection encounter after
        // some runs were already grouped (v48). Re-running the regroup must fold
        // their standalone cards into the EXISTING run, not spawn a duplicate,
        // and must preserve the run's loot-latched Completed flag.
        let mut db = CombatDatabase::open_in_memory().unwrap();
        db.conn
            .execute_batch(
                r#"
                INSERT INTO fights
                  (started_at, ended_at, dungeon, map_seed, boss_object_type, boss_name,
                   boss_max_hp, boss_start_hp, local_object_id, local_char_id, killed,
                   encounter_id, encounter_run_id, boss_group)
                  VALUES
                  (100, 108, 'Realm', 777, 47909, 'Towering Perfection', 10, 10, 9, 42, 0, 'towering_perfection', 'tp-run', 'adept_encounter'),
                  (101, 109, 'Realm', 777, 47916, 'Lower Imperfection', 10, 10, 9, 42, 0, 'towering_perfection', 'tp-run', 'adept_encounter'),
                  (130, 135, 'Realm', 777, 47914, 'Toppled Green Cube', 10, 10, 9, 42, 0, NULL, NULL, 'adept_encounter');
                INSERT INTO encounter_runs (run_id, encounter_id, dungeon, started_at, ended_at, killed)
                  VALUES ('tp-run', 'towering_perfection', 'Realm', 100, 109, 1);
                "#,
            )
            .unwrap();

        db.regroup_realm_encounters().unwrap();

        let distinct_runs: i64 = db
            .conn
            .query_row(
                "SELECT COUNT(DISTINCT encounter_run_id) FROM fights
                 WHERE boss_object_type IN (47909, 47914, 47916)",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            distinct_runs, 1,
            "cube must join the existing run, not duplicate it"
        );

        let cube_run: String = db
            .conn
            .query_row(
                "SELECT encounter_run_id FROM fights WHERE boss_object_type = 47914",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            cube_run, "tp-run",
            "cube attaches to the pre-existing run id"
        );

        let killed: i64 = db
            .conn
            .query_row(
                "SELECT killed FROM encounter_runs WHERE run_id = 'tp-run'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(killed, 1, "loot-latched Completed flag is preserved");

        let summaries = db
            .encounter_summaries(
                &FightQuery::default(),
                10,
                None,
                &db.display_variants().unwrap(),
            )
            .unwrap();
        assert_eq!(
            summaries.len(),
            1,
            "still a single Towering Perfection card"
        );
        assert_eq!(summaries[0].boss_name, "Towering Perfection");
    }

    #[test]
    fn regroup_realm_encounters_splits_on_seed_and_time() {
        // A different realm visit (new seed) and a time-gapped repeat must not
        // merge into the same card.
        let mut db = CombatDatabase::open_in_memory().unwrap();
        let gap = 40 * 60 * 1000; // > RUN_GAP_MS
        db.conn
            .execute(
                "INSERT INTO fights
                  (started_at, ended_at, dungeon, map_seed, boss_object_type, boss_name,
                   boss_max_hp, boss_start_hp, local_object_id, local_char_id, killed,
                   encounter_id, encounter_run_id, boss_group)
                  VALUES (100, 108, 'Realm', 555, 22018, 'Pentaract Tower', 10, 10, 9, 42, 1, NULL, NULL, 'adept_encounter')",
                [],
            )
            .unwrap();
        // Same seed but a long time later -> separate run.
        db.conn
            .execute(
                "INSERT INTO fights
                  (started_at, ended_at, dungeon, map_seed, boss_object_type, boss_name,
                   boss_max_hp, boss_start_hp, local_object_id, local_char_id, killed,
                   encounter_id, encounter_run_id, boss_group)
                  VALUES (?1, ?2, 'Realm', 555, 22018, 'Pentaract Tower', 10, 10, 9, 42, 1, NULL, NULL, 'adept_encounter')",
                params![100 + gap, 108 + gap],
            )
            .unwrap();
        // Different seed -> separate run.
        db.conn
            .execute(
                "INSERT INTO fights
                  (started_at, ended_at, dungeon, map_seed, boss_object_type, boss_name,
                   boss_max_hp, boss_start_hp, local_object_id, local_char_id, killed,
                   encounter_id, encounter_run_id, boss_group)
                  VALUES (105, 113, 'Realm', 999, 22018, 'Pentaract Tower', 10, 10, 9, 42, 1, NULL, NULL, 'adept_encounter')",
                [],
            )
            .unwrap();

        db.regroup_realm_encounters().unwrap();

        let distinct_runs: i64 = db
            .conn
            .query_row(
                "SELECT COUNT(DISTINCT encounter_run_id) FROM fights",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(distinct_runs, 3, "seed and time gaps split runs");
    }

    #[test]
    fn regroup_realm_encounters_folds_angry_hornets_into_nest() {
        // Historical Hornet's Nest (34603) + three standalone Angry Hornet
        // (34604) fights from one realm visit must fold into a single Hornet's
        // Nest encounter card, and the hornet rows must be preserved (the
        // migration folds instead of deleting).
        let mut db = CombatDatabase::open_in_memory().unwrap();
        db.conn
            .execute_batch(
                r#"
                INSERT INTO fights
                  (started_at, ended_at, dungeon, map_seed, boss_object_type, boss_name,
                   boss_max_hp, boss_start_hp, local_object_id, local_char_id, killed,
                   encounter_id, encounter_run_id, boss_group)
                  VALUES
                  (100, 120, 'Realm', 777, 34603, 'Hornet''s Nest', 10, 10, 9, 42, 1, NULL, NULL, NULL),
                  (101, 105, 'Realm', 777, 34604, 'Angry Hornet',  10, 10, 9, 42, 1, NULL, NULL, NULL),
                  (106, 110, 'Realm', 777, 34604, 'Angry Hornet',  10, 10, 9, 42, 1, NULL, NULL, NULL),
                  (111, 115, 'Realm', 777, 34604, 'Angry Hornet',  10, 10, 9, 42, 1, NULL, NULL, NULL);
                "#,
            )
            .unwrap();

        db.regroup_realm_encounters().unwrap();

        // No hornet was deleted.
        let hornets: i64 = db
            .conn
            .query_row(
                "SELECT COUNT(*) FROM fights WHERE boss_object_type = 34604",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(hornets, 3, "angry hornets must be folded, not purged");

        // Nest and all hornets share one encounter run; nothing left standalone.
        let distinct_runs: i64 = db
            .conn
            .query_row(
                "SELECT COUNT(DISTINCT encounter_run_id) FROM fights",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(distinct_runs, 1, "nest and hornets share one run");
        let nulls: i64 = db
            .conn
            .query_row(
                "SELECT COUNT(*) FROM fights WHERE encounter_run_id IS NULL",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(nulls, 0, "no fight left standalone");

        // One grouped Hornet's Nest card holding all four phases.
        let summaries = db
            .encounter_summaries(
                &FightQuery::default(),
                10,
                None,
                &db.display_variants().unwrap(),
            )
            .unwrap();
        assert_eq!(summaries.len(), 1);
        assert_eq!(summaries[0].boss_name, "Hornet's Nest");
        assert_eq!(summaries[0].phase_count, 4);
    }

    #[test]
    fn regroup_realm_encounters_folds_legion_orbs_into_missionary() {
        // Historical Legion Missionary (53013) + Holy Orb (53017) + Chaos Orb
        // (53018) fights from one realm visit must fold into a single Legion
        // Missionary encounter card, preserving the orb rows (the migration
        // folds instead of deleting).
        let mut db = CombatDatabase::open_in_memory().unwrap();
        db.conn
            .execute_batch(
                r#"
                INSERT INTO fights
                  (started_at, ended_at, dungeon, map_seed, boss_object_type, boss_name,
                   boss_max_hp, boss_start_hp, local_object_id, local_char_id, killed,
                   encounter_id, encounter_run_id, boss_group)
                  VALUES
                  (100, 120, 'Realm', 888, 53013, 'Legion Missionary',           10, 10, 9, 42, 1, NULL, NULL, NULL),
                  (101, 105, 'Realm', 888, 53017, 'Legion Missionary Holy Orb',  10, 10, 9, 42, 1, NULL, NULL, NULL),
                  (106, 110, 'Realm', 888, 53018, 'Legion Missionary Chaos Orb', 10, 10, 9, 42, 1, NULL, NULL, NULL);
                "#,
            )
            .unwrap();

        db.regroup_realm_encounters().unwrap();

        // No orb was deleted.
        let orbs: i64 = db
            .conn
            .query_row(
                "SELECT COUNT(*) FROM fights WHERE boss_object_type IN (53017, 53018)",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(orbs, 2, "orbs must be folded, not purged");

        // Missionary and both orbs share one encounter run; nothing standalone.
        let nulls: i64 = db
            .conn
            .query_row(
                "SELECT COUNT(*) FROM fights WHERE encounter_run_id IS NULL",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(nulls, 0, "no fight left standalone");

        // One grouped Legion Missionary card holding all three phases.
        let summaries = db
            .encounter_summaries(
                &FightQuery::default(),
                10,
                None,
                &db.display_variants().unwrap(),
            )
            .unwrap();
        assert_eq!(summaries.len(), 1);
        assert_eq!(summaries[0].boss_name, "Legion Missionary");
        assert_eq!(summaries[0].phase_count, 3);
    }

    #[test]
    fn regroup_dungeon_instances_folds_crate_into_boss_card() {
        // A Sunken Treasure crate (28065) recorded standalone in a Davy Jones'
        // Locker instance must join the boss run for the same seed, so the crate
        // and boss show as one dungeon card instead of two.
        let mut db = CombatDatabase::open_in_memory().unwrap();
        db.insert_fight(&grouped_fight(
            "Davy Jones' Locker",
            3634,
            "Davy Jones",
            "run-dj",
            5_000,
            true,
            300_000,
        ))
        .unwrap();
        // The crate row: same char/dungeon/seed, but NULL run id (legacy build).
        db.conn
            .execute(
                "INSERT INTO fights
                  (started_at, ended_at, dungeon, map_seed, boss_object_type, boss_name,
                   boss_max_hp, boss_start_hp, local_object_id, local_char_id, killed,
                   encounter_id, encounter_run_id, boss_group)
                  VALUES (1000, 1500, 'Davy Jones'' Locker', 42, 28065, 'Sunken Treasure',
                          5000, 5000, 1000, 777, 1, NULL, NULL, 'treasure_crate')",
                [],
            )
            .unwrap();

        db.regroup_dungeon_instances().unwrap();

        let nulls: i64 = db
            .conn
            .query_row(
                "SELECT COUNT(*) FROM fights WHERE encounter_run_id IS NULL",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(nulls, 0, "crate must not stay standalone");

        // One grouped card, headlined by the dungeon with the boss as anchor.
        let list = db.list_fights(&FightQuery::default(), 50).unwrap();
        assert_eq!(list.len(), 1, "crate folds into the boss card");
        let g = &list[0];
        assert!(g.is_encounter());
        assert_eq!(g.boss_name, "Davy Jones' Locker");
        assert_eq!(
            g.boss_object_type, 3634,
            "boss anchors the card, not the crate"
        );
        assert_eq!(g.phase_count, 2);
        assert!(g.killed);
    }

    #[test]
    fn crate_never_hijacks_dungeon_anchor() {
        // A crate opened (and thus "ended") after the boss died must not become
        // the card's anchor icon/subtitle: the real boss always headlines.
        let mut db = CombatDatabase::open_in_memory().unwrap();
        db.insert_fight(&grouped_fight(
            "Davy Jones' Locker",
            3634,
            "Davy Jones",
            "run-dj",
            1_000,
            true,
            300_000,
        ))
        .unwrap();
        db.insert_fight(&grouped_fight(
            "Davy Jones' Locker",
            28065,
            "Sunken Treasure",
            "run-dj",
            90_000, // opens well after the boss dies
            true,
            5_000,
        ))
        .unwrap();

        let list = db.list_fights(&FightQuery::default(), 50).unwrap();
        assert_eq!(list.len(), 1);
        let g = &list[0];
        assert_eq!(
            g.boss_object_type, 3634,
            "boss anchors over the later crate"
        );
        assert_eq!(g.boss_max_hp, 300_000);
    }

    #[test]
    fn forax_run_anchors_on_acidus_not_waste() {
        // A full Forax run: the curated "Waste" miniboss encounter (45917) plus
        // the standalone bosses Heartbat and Acidus (45827, the real final boss)
        // and a Satellite Core crate opened last. The card must headline on
        // Acidus, not the Waste miniboss whose encounter declares its own anchor.
        let mut db = CombatDatabase::open_in_memory().unwrap();
        db.insert_fight(&grouped_fight(
            "Forax",
            45916,
            "Heartbat",
            "run-forax",
            1_000,
            true,
            200_000,
        ))
        .unwrap();
        db.insert_fight(&grouped_fight(
            "Forax",
            45917,
            "Waste",
            "run-forax",
            2_000,
            true,
            250_000,
        ))
        .unwrap();
        db.insert_fight(&grouped_fight(
            "Forax",
            45827,
            "Acidus",
            "run-forax",
            3_000,
            true,
            400_000,
        ))
        .unwrap();
        db.insert_fight(&grouped_fight(
            "Forax",
            45909,
            "Satellite Core",
            "run-forax",
            9_000,
            true,
            5_000,
        ))
        .unwrap();

        let list = db.list_fights(&FightQuery::default(), 50).unwrap();
        assert_eq!(list.len(), 1, "the whole Forax run is one card");
        let g = &list[0];
        assert_eq!(
            g.boss_object_type, 45827,
            "Acidus anchors the card, not the Waste miniboss or the crate"
        );
    }

    #[test]
    fn search_and_list_filters() {
        let mut db = CombatDatabase::open_in_memory().unwrap();
        let mut a = sample_fight();
        a.local_char_id = 777;
        a.dungeon = "Mad Lab".to_string();
        a.boss_object_type = 100;
        a.boss_name = "Dr Terrible".to_string();
        let mut b = sample_fight();
        b.local_char_id = 0; // legacy/unknown identity
        b.dungeon = "Sprite World".to_string();
        b.boss_object_type = 200;
        b.boss_name = "Limon".to_string();
        db.insert_fight(&a).unwrap();
        db.insert_fight(&b).unwrap();

        // Text filter on boss name.
        let q = FightQuery {
            text: Some("limon".into()),
            ..Default::default()
        };
        assert_eq!(db.search_fights(&q, 10).unwrap().len(), 1);
        assert_eq!(db.list_fights(&q, 10).unwrap().len(), 1);

        // Dungeon filter.
        let q = FightQuery {
            dungeon: Some("Mad Lab".into()),
            ..Default::default()
        };
        let got = db.search_fights(&q, 10).unwrap();
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].boss_name, "Dr Terrible");

        // Boss object type filter.
        let q = FightQuery {
            boss_object_type: Some(200),
            ..Default::default()
        };
        assert_eq!(db.search_fights(&q, 10).unwrap().len(), 1);

        // Character filter excludes unknown-identity (0) fights.
        let q = FightQuery {
            char_id: Some(777),
            ..Default::default()
        };
        let got = db.search_fights(&q, 10).unwrap();
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].local_char_id, 777);

        // Empty query returns everything, newest first.
        let all = db.list_fights(&FightQuery::default(), 10).unwrap();
        assert_eq!(all.len(), 2);
        // Summary carries participant count + local object type.
        let summary = all.iter().find(|s| s.local_char_id == 777).unwrap();
        assert_eq!(summary.participant_count, 2);
        assert_eq!(summary.local_object_type, Some(0x0321));
    }

    #[test]
    fn fight_detail_round_trip() {
        let mut db = CombatDatabase::open_in_memory().unwrap();
        let mut fight = sample_fight();
        fight.spirits = 8;
        let id = db.insert_fight(&fight).unwrap();
        let detail = db.fight_detail(id).unwrap().unwrap();
        assert_eq!(detail.participants.len(), 2);
        assert_eq!(detail.local_char_id, 777);
        assert_eq!(detail.spirits, 8, "spirits persist through the DB");
        assert!(db.fight_detail(999_999).unwrap().is_none());
    }

    #[test]
    fn leisurely_mode_persists_on_the_fight_and_its_run_card() {
        let mut db = CombatDatabase::open_in_memory().unwrap();
        // A Moonlight Village run's phases all record the mode; the grouped card
        // is labelled from it.
        for (object_type, leisurely) in [(20450, true), (20451, false)] {
            let mut f = flawless_fight("Moonlight Village", object_type, vec![]);
            f.encounter_id = Some("dungeon_run".to_string());
            f.encounter_run_id = Some("mv-leisurely".to_string());
            f.leisurely = leisurely;
            db.insert_fight(&f).unwrap();
        }
        // An untouched dungeon is never labelled.
        db.insert_fight(&flawless_fight("Fungal Cavern", 45712, vec![]))
            .unwrap();

        let cards = db.list_fights(&FightQuery::default(), 50).unwrap();
        let mv = cards
            .iter()
            .find(|c| c.dungeon == "Moonlight Village")
            .expect("Moonlight Village card");
        assert!(mv.leisurely, "any phase carrying the mode labels the run");
        assert!(
            cards
                .iter()
                .find(|c| c.dungeon == "Fungal Cavern")
                .is_some_and(|c| !c.leisurely),
            "other dungeons are not labelled",
        );
        assert!(
            db.encounter_detail("mv-leisurely")
                .unwrap()
                .unwrap()
                .leisurely
        );
        // Each phase keeps its own column value; the card aggregates them.
        let stored: i64 = db
            .conn
            .query_row(
                "SELECT leisurely FROM fights WHERE boss_object_type = 20451",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(stored, 0, "a phase without the mode stores 0");
    }

    #[test]
    fn shatters_hard_mode_labels_a_run_only_when_every_main_boss_was_hard_mode() {
        let mut db = CombatDatabase::open_in_memory().unwrap();
        // A full hard-mode run: Valen, Nox and King Azamoth all recorded.
        for object_type in [29003, 29021, 29039] {
            let mut f = flawless_fight("The Shatters", object_type, vec![]);
            f.encounter_id = Some("shtrs".to_string());
            f.encounter_run_id = Some("shtrs-hm".to_string());
            f.shatters_hm = true;
            db.insert_fight(&f).unwrap();
        }
        // The Idol and The Source are objects, not renamed bosses, so they never
        // carry the mode and must not veto the run card.
        for object_type in [33280, 33346] {
            let mut f = flawless_fight("The Shatters", object_type, vec![]);
            f.encounter_id = Some("shtrs".to_string());
            f.encounter_run_id = Some("shtrs-hm".to_string());
            db.insert_fight(&f).unwrap();
        }
        // A run that unlocked the bridge but not The Source: hard-mode Valen,
        // regular Twilight Archmage.
        for (object_type, shatters_hm) in [(29003, true), (29021, false)] {
            let mut f = flawless_fight("The Shatters", object_type, vec![]);
            f.encounter_id = Some("shtrs".to_string());
            f.encounter_run_id = Some("shtrs-bridge-only".to_string());
            f.shatters_hm = shatters_hm;
            db.insert_fight(&f).unwrap();
        }
        // A regular run.
        let mut plain = flawless_fight("The Shatters", 29003, vec![]);
        plain.encounter_id = Some("shtrs".to_string());
        plain.encounter_run_id = Some("shtrs-plain".to_string());
        db.insert_fight(&plain).unwrap();

        let cards = db.list_fights(&FightQuery::default(), 50).unwrap();
        let card = |run: &str| {
            cards
                .iter()
                .find(|c| c.encounter_run_id.as_deref() == Some(run))
                .unwrap_or_else(|| panic!("card for {run}"))
        };
        assert!(card("shtrs-hm").shatters_hm, "every boss was hard mode");
        assert!(
            !card("shtrs-bridge-only").shatters_hm,
            "a regular Archmage keeps the run card regular"
        );
        assert!(!card("shtrs-plain").shatters_hm);
        assert!(
            db.encounter_detail("shtrs-hm")
                .unwrap()
                .unwrap()
                .shatters_hm,
            "the run page agrees with the list card"
        );
        assert!(
            !db.encounter_detail("shtrs-bridge-only")
                .unwrap()
                .unwrap()
                .shatters_hm
        );
        // Per-phase values stay per-phase: the flag lives on the renamed boss.
        let stored: i64 = db
            .conn
            .query_row(
                "SELECT shatters_hm FROM fights WHERE encounter_run_id = 'shtrs-bridge-only'
                 AND boss_object_type = 29021",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(stored, 0, "the regular phase stores 0");
        // A standalone (ungrouped) hard-mode fight carries its own flag.
        let mut solo = flawless_fight("The Shatters", 29021, vec![]);
        solo.shatters_hm = true;
        db.insert_fight(&solo).unwrap();
        assert!(
            db.list_fights(&FightQuery::default(), 50)
                .unwrap()
                .iter()
                .any(|c| c.encounter_run_id.is_none() && c.shatters_hm),
            "an ungrouped hard-mode fight keeps the flag"
        );
    }

    #[test]
    fn summary_surfaces_local_death_and_stored_skin() {
        let mut db = CombatDatabase::open_in_memory().unwrap();
        // Baseline: local player nexused (survived), default skin -> not "died".
        let alive = sample_fight();
        db.insert_fight(&alive).unwrap();

        // A separate fight where the local player died on a skinned character.
        let mut died = sample_fight();
        died.started_at = 500_000;
        died.ended_at = 560_000;
        died.local_char_id = 888;
        died.killed = false;
        let local = died.participants.iter_mut().find(|p| p.is_local).unwrap();
        local.end_status = ParticipantEndStatus::Died { grave_type: 1830 };
        local.skin_id = 4242;
        local.tex1 = 0x0100_00ff;
        local.tex2 = 0x0100_ff00;
        db.insert_fight(&died).unwrap();

        let all = db.list_fights(&FightQuery::default(), 10).unwrap();

        let survived = all.iter().find(|s| s.local_char_id == 777).unwrap();
        assert!(!survived.local_died);
        assert_eq!(survived.local_skin_id, 0);

        let dead = all.iter().find(|s| s.local_char_id == 888).unwrap();
        assert!(dead.local_died);
        assert_eq!(dead.local_skin_id, 4242);
        assert_eq!(dead.local_tex1, 0x0100_00ff);
        assert_eq!(dead.local_tex2, 0x0100_ff00);
    }

    #[test]
    fn death_broadcast_repairs_a_stored_nexused_participant() {
        let mut db = CombatDatabase::open_in_memory().unwrap();
        let mut fight = fight_with_players("Oryx's Sanctuary", 1_000_000, &["Pillar", "Bystander"]);
        for p in &mut fight.participants {
            p.end_status = ParticipantEndStatus::Nexused;
        }
        db.insert_fight(&fight).unwrap();

        // The broadcast for a death inside the fight's window arrives afterwards.
        // picture_type 1837 is the 8/8 default gravestone.
        db.insert_death_broadcast("Pillar", "Oryx the Mad God", 1837, 1_020_000)
            .unwrap();
        assert_eq!(db.repair_remote_deaths().unwrap(), 1);

        // The named participant is corrected with the exact grave carried by the
        // notification; everyone else keeps the nexus verdict.
        let repaired: (String, i64) = db
            .conn
            .query_row(
                "SELECT end_status, grave_type FROM fight_participants WHERE name = 'Pillar'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(repaired, ("died".to_string(), 1837));
        let bystander: String = db
            .conn
            .query_row(
                "SELECT end_status FROM fight_participants WHERE name = 'Bystander'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(bystander, "nexused");
        assert_eq!(db.repair_remote_deaths().unwrap(), 0, "idempotent");
    }

    #[test]
    fn death_broadcast_does_not_repair_an_earlier_encounter() {
        // Zlenkku/Gunaj case at the database level: the player cleared the
        // Gemsbok encounter alive, then died in the Oryx encounter seconds
        // later. The repair must mark every fight card active at the death --
        // both Oryx phase rows and a separately tracked minion card -- and
        // leave the already-finished Gemsbok roster untouched.
        let mut db = CombatDatabase::open_in_memory().unwrap();
        let mut gemsbok = fight_with_players("Oryx's Sanctuary", 1_000_000, &["Pillar"]);
        gemsbok.ended_at = 1_030_000;
        gemsbok.encounter_id = Some("dungeon_run".into());
        gemsbok.encounter_run_id = Some("run-1".into());
        gemsbok.participants[0].end_status = ParticipantEndStatus::Nexused;
        let gemsbok_id = db.insert_fight(&gemsbok).unwrap();

        let mut oryx = fight_with_players("Oryx's Sanctuary", 1_035_000, &["Pillar"]);
        oryx.ended_at = 1_060_000;
        oryx.encounter_id = Some("o3_oryx".into());
        oryx.encounter_run_id = Some("run-1".into());
        oryx.participants[0].end_status = ParticipantEndStatus::Nexused;
        let oryx_id = db.insert_fight(&oryx).unwrap();

        let mut messengers = fight_with_players("Oryx's Sanctuary", 1_036_000, &["Pillar"]);
        messengers.ended_at = 1_060_000;
        messengers.encounter_id = Some("o3_oryx".into());
        messengers.encounter_run_id = Some("run-1".into());
        messengers.participants[0].end_status = ParticipantEndStatus::Nexused;
        let messengers_id = db.insert_fight(&messengers).unwrap();

        // A separately tracked minion card, under a different encounter id.
        let mut minion = fight_with_players("Oryx's Sanctuary", 1_036_500, &["Pillar"]);
        minion.ended_at = 1_060_000;
        minion.encounter_id = Some("o3_minions".into());
        minion.encounter_run_id = Some("run-1".into());
        minion.participants[0].end_status = ParticipantEndStatus::Nexused;
        let minion_id = db.insert_fight(&minion).unwrap();

        db.insert_death_broadcast("Pillar", "Oryx the Mad God", 1837, 1_040_000)
            .unwrap();
        assert_eq!(
            db.repair_remote_deaths().unwrap(),
            3,
            "all fight cards active at the death are repaired"
        );

        let status = |fight_id: i64| -> (String, i64) {
            db.conn
                .query_row(
                    "SELECT end_status, grave_type FROM fight_participants
                     WHERE fight_id = ?1 AND name = 'Pillar'",
                    params![fight_id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .unwrap()
        };
        assert_eq!(status(gemsbok_id), ("nexused".to_string(), 0));
        assert_eq!(status(oryx_id), ("died".to_string(), 1837));
        assert_eq!(status(messengers_id), ("died".to_string(), 1837));
        assert_eq!(status(minion_id), ("died".to_string(), 1837));
    }

    #[test]
    fn death_broadcast_waits_for_a_late_stored_fight_then_retires() {
        let mut db = CombatDatabase::open_in_memory().unwrap();
        let now = chrono::Utc::now().timestamp_millis();
        db.insert_death_broadcast("Late", "Oryx the Mad God", 0, now)
            .unwrap();

        // The fight has not been written yet: the broadcast must stay pending.
        assert_eq!(db.repair_remote_deaths().unwrap(), 0);
        let processed: i64 = db
            .conn
            .query_row("SELECT processed FROM death_broadcasts", [], |r| r.get(0))
            .unwrap();
        assert_eq!(processed, 0, "a young miss is retried");

        // The fight lands a moment later; the same broadcast repairs it.
        let mut fight = fight_with_players("Oryx's Sanctuary", 1_000_000, &["Late"]);
        fight.started_at = now - 5_000;
        fight.ended_at = now + 5_000;
        fight.participants[0].end_status = ParticipantEndStatus::Nexused;
        db.insert_fight(&fight).unwrap();
        assert_eq!(db.repair_remote_deaths().unwrap(), 0, "retry is deferred");
        db.conn
            .execute("UPDATE death_broadcasts SET next_attempt_at=0", [])
            .unwrap();
        assert_eq!(db.repair_remote_deaths().unwrap(), 1);
        let processed: i64 = db
            .conn
            .query_row("SELECT processed FROM death_broadcasts", [], |r| r.get(0))
            .unwrap();
        assert_eq!(processed, 1, "an applied broadcast is retired");
        assert_eq!(db.repair_remote_deaths().unwrap(), 0);
    }

    #[test]
    fn death_broadcast_retry_misses_do_not_starve_newer_matches() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("combat.db");
        let mut db = CombatDatabase::open_writer(&path).unwrap();
        let now = chrono::Utc::now().timestamp_millis();
        for n in 0..16 {
            db.insert_death_broadcast(&format!("Missing{n}"), "a Spider", 0, now)
                .unwrap();
        }
        let mut fight = fight_with_players("Mad Lab", now - 5_000, &["Found"]);
        fight.ended_at = now + 5_000;
        fight.participants[0].end_status = ParticipantEndStatus::Nexused;
        db.insert_fight(&fight).unwrap();
        db.insert_death_broadcast("Found", "a Spider", 0, now + 1)
            .unwrap();
        assert_eq!(db.repair_remote_deaths().unwrap(), 0);
        drop(db);
        let mut db = CombatDatabase::open_writer(&path).unwrap();
        assert_eq!(db.repair_remote_deaths().unwrap(), 1);
        let misses: i64 = db
            .conn
            .query_row(
                "SELECT COUNT(*) FROM death_broadcasts WHERE processed=0 AND next_attempt_at>0",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(misses, 16, "unmatched broadcasts remain eligible for retry");
        let mut stmt = db
            .conn
            .prepare(
                "EXPLAIN QUERY PLAN SELECT id FROM death_broadcasts
                 WHERE processed=0 AND next_attempt_at<=?1
                 ORDER BY next_attempt_at, occurred_at, id LIMIT 16",
            )
            .unwrap();
        let plan: Vec<String> = stmt
            .query_map([now], |r| r.get(3))
            .unwrap()
            .collect::<SqlResult<_>>()
            .unwrap();
        assert!(
            plan.iter()
                .any(|s| s.contains("idx_death_broadcasts_retry")),
            "{plan:?}"
        );
        assert!(!plan.iter().any(|s| s.contains("TEMP B-TREE")), "{plan:?}");
    }

    #[test]
    fn death_broadcast_candidates_use_the_fight_time_index_first() {
        let db = CombatDatabase::open_in_memory().unwrap();
        let mut stmt = db
            .conn
            .prepare(&format!("EXPLAIN QUERY PLAN {REMOTE_DEATH_CANDIDATES_SQL}"))
            .unwrap();
        let plan: Vec<String> = stmt
            .query_map(params![1_000_000, 1_030_000], |r| r.get(3))
            .unwrap()
            .collect::<SqlResult<_>>()
            .unwrap();
        assert!(plan[0].contains("idx_fights_ended"), "{plan:?}");
        assert!(plan[0].contains("ended_at>?"), "{plan:?}");
        assert!(
            plan[1].contains("SEARCH fp") && plan[1].contains("fight_id=?"),
            "{plan:?}"
        );
    }

    #[test]
    fn death_broadcast_repairs_long_fights_without_touching_old_departures() {
        let mut db = CombatDatabase::open_in_memory().unwrap();
        let now = chrono::Utc::now().timestamp_millis();
        let mut old = fight_with_players("Mad Lab", now - 86_400_000, &["Pillar"]);
        old.participants[0].end_status = ParticipantEndStatus::Nexused;
        let old_id = db.insert_fight(&old).unwrap();
        let mut recent = fight_with_players("Mad Lab", now - 3_600_000, &["Pillar"]);
        recent.ended_at = now + 60_000;
        recent.participants[0].end_status = ParticipantEndStatus::Nexused;
        db.insert_fight(&recent).unwrap();
        db.insert_death_broadcast("Pillar", "a Spider", 0, now)
            .unwrap();

        assert_eq!(db.repair_remote_deaths().unwrap(), 1);
        let status: String = db
            .conn
            .query_row(
                "SELECT end_status FROM fight_participants WHERE fight_id = ?1",
                params![old_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(status, "nexused");
    }

    #[test]
    fn death_broadcast_retry_schedule_is_added_to_existing_databases() {
        let mut db = CombatDatabase::open_in_memory().unwrap();
        db.conn
            .execute_batch(
                "DROP INDEX idx_death_broadcasts_retry;
                 ALTER TABLE death_broadcasts DROP COLUMN next_attempt_at;
                 PRAGMA user_version = 67;",
            )
            .unwrap();
        db.insert_death_broadcast(
            "Late",
            "a Spider",
            0,
            chrono::Utc::now().timestamp_millis() - 16 * 60 * 1000,
        )
        .unwrap();
        db.initialize(None).unwrap();
        assert!(db
            .column_exists("death_broadcasts", "next_attempt_at")
            .unwrap());
        assert!(db.column_exists("death_broadcasts", "grave_type").unwrap());
        assert_eq!(db.repair_remote_deaths().unwrap(), 0);
        let processed: i64 = db
            .conn
            .query_row("SELECT processed FROM death_broadcasts", [], |r| r.get(0))
            .unwrap();
        assert_eq!(
            processed, 1,
            "old broadcasts remain recoverable after migration"
        );
    }

    #[test]
    fn death_broadcast_time_index_is_added_to_existing_databases() {
        let mut db = CombatDatabase::open_in_memory().unwrap();
        db.conn
            .execute_batch("DROP INDEX idx_fights_ended; PRAGMA user_version = 65;")
            .unwrap();
        db.initialize(None).unwrap();
        let index: String = db
            .conn
            .query_row(
                "SELECT name FROM sqlite_master WHERE name = 'idx_fights_ended'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(index, "idx_fights_ended");
    }

    #[test]
    fn death_broadcast_repair_ignores_other_names_and_windows() {
        let mut db = CombatDatabase::open_in_memory().unwrap();
        let mut fight = fight_with_players("Mad Lab", 10_000, &["Pillar"]);
        fight.participants[0].end_status = ParticipantEndStatus::Nexused;
        db.insert_fight(&fight).unwrap();
        // Ten minutes later: outside the fight window.
        db.insert_death_broadcast("Pillar", "a Spider", 0, 610_000)
            .unwrap();
        assert_eq!(db.repair_remote_deaths().unwrap(), 0);
        // In the window, but another player died.
        db.insert_death_broadcast("Someone", "a Spider", 0, 20_000)
            .unwrap();
        assert_eq!(db.repair_remote_deaths().unwrap(), 0);
        let status: String = db
            .conn
            .query_row(
                "SELECT end_status FROM fight_participants WHERE name = 'Pillar'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(status, "nexused");
    }

    #[test]
    fn death_broadcast_repair_leaves_presence_alone() {
        // Presence is not overridden by a broadcast: the same rule the live
        // finalize pass applies (death evidence beats a departure, not presence).
        let mut db = CombatDatabase::open_in_memory().unwrap();
        let fight = fight_with_players("Mad Lab", 1_000, &["Present"]);
        db.insert_fight(&fight).unwrap();
        db.insert_death_broadcast("Present", "a Spider", 0, 20_000)
            .unwrap();
        assert_eq!(db.repair_remote_deaths().unwrap(), 0);
    }

    #[test]
    fn death_broadcast_repair_runs_during_deferred_maintenance() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("combat_history.db");
        {
            let mut db = CombatDatabase::open_writer(&path).unwrap();
            let mut fight = fight_with_players("Oryx's Sanctuary", 1_000_000, &["Pillar"]);
            fight.participants[0].end_status = ParticipantEndStatus::Nexused;
            db.insert_fight(&fight).unwrap();
            // Stored, but not applied yet: only the open pass (or the live drain)
            // repairs stored rows.
            db.insert_death_broadcast("Pillar", "Oryx the Mad God", 0, 1_030_000)
                .unwrap();
            let before: String = db
                .conn
                .query_row(
                    "SELECT end_status FROM fight_participants WHERE name = 'Pillar'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(before, "nexused");
        }
        let mut db = CombatDatabase::open_writer(&path).unwrap();
        finish_recurring_repairs(&mut db, None);
        let after: String = db
            .conn
            .query_row(
                "SELECT end_status FROM fight_participants WHERE name = 'Pillar'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            after, "died",
            "deferred maintenance applies stored broadcasts"
        );
    }

    /// Build a standalone fight with an explicit set of participant IGNs.
    fn fight_with_players(dungeon: &str, started: i64, names: &[&str]) -> CompletedFight {
        let mut f = sample_fight();
        f.dungeon = dungeon.to_string();
        f.started_at = started;
        f.ended_at = started + 30_000;
        f.encounter_id = None;
        f.encounter_run_id = None;
        f.participants = names
            .iter()
            .enumerate()
            .map(|(i, name)| FightParticipant {
                object_id: 500 + i as i32,
                object_type: 0x0321,
                skin_id: 0,
                tex1: 0,
                tex2: 0,
                name: name.to_string(),
                equipment: [-1; 4],
                equipment_enchants: Default::default(),
                damage: 1_000,
                hits: 10,
                is_local: false,
                provenance: DamageProvenance::Observed,
                end_status: ParticipantEndStatus::Present,
                pet: None,
                damage_taken: None,
                damage_taken_provenance: DamageTakenProvenance::Observed,
                damage_blocked: None,
                guarded_damage: None,
                guarded_hits: None,
                summon_damage: 0,
                summon_hits: 0,
                summons: Vec::new(),
                weapons: Vec::new(),
                packet_damage: 0,
                packet_hits: 0,
                damage_taken_hits: None,
            })
            .collect();
        f
    }

    #[test]
    fn player_name_filter_matches_standalone_grouped_and_all_query_paths() {
        let mut db = CombatDatabase::open_in_memory().unwrap();
        // Two standalone fights with different rosters.
        db.insert_fight(&fight_with_players("Mad Lab", 1_000, &["Alice", "Bob"]))
            .unwrap();
        db.insert_fight(&fight_with_players("Sprite World", 2_000, &["Carol"]))
            .unwrap();
        // A grouped encounter (two phases) where only Dave took part.
        let mut p1 = fight_with_players("The Nest", 3_000, &["Dave"]);
        p1.encounter_id = Some("dungeon_run".to_string());
        p1.encounter_run_id = Some("run-p".to_string());
        let mut p2 = fight_with_players("The Nest", 40_000, &["Dave"]);
        p2.encounter_id = Some("dungeon_run".to_string());
        p2.encounter_run_id = Some("run-p".to_string());
        db.insert_fight(&p1).unwrap();
        db.insert_fight(&p2).unwrap();

        // Standalone match across list_fights, search_fights and selections.
        let q = FightQuery {
            player_name: Some("Alice".into()),
            ..Default::default()
        };
        assert_eq!(db.list_fights(&q, 50).unwrap().len(), 1);
        let got = db.search_fights(&q, 50).unwrap();
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].dungeon, "Mad Lab");
        assert_eq!(db.selections_matching(&q).unwrap().len(), 1);

        // A player in a different fight only matches that fight.
        let q = FightQuery {
            player_name: Some("Carol".into()),
            ..Default::default()
        };
        let got = db.search_fights(&q, 50).unwrap();
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].dungeon, "Sprite World");

        // Grouped encounter: matching any phase returns the one grouped row.
        let q = FightQuery {
            player_name: Some("Dave".into()),
            ..Default::default()
        };
        let list = db.list_fights(&q, 50).unwrap();
        assert_eq!(list.len(), 1);
        assert!(list[0].is_encounter());
        let sels = db.selections_matching(&q).unwrap();
        assert_eq!(sels.len(), 1);

        // An unknown IGN matches nothing.
        let q = FightQuery {
            player_name: Some("Nobody".into()),
            ..Default::default()
        };
        assert_eq!(db.list_fights(&q, 50).unwrap().len(), 0);

        // Suggestions list every real IGN and excludes synthetic placeholders.
        let players = db.distinct_players().unwrap();
        let names: Vec<&str> = players.iter().map(|(n, ..)| n.as_str()).collect();
        assert!(names.contains(&"Alice"));
        assert!(names.contains(&"Bob"));
        assert!(names.contains(&"Carol"));
        assert!(names.contains(&"Dave"));
        assert!(!names.contains(&"You"));
        assert!(!names.contains(&"Unknown"));
        // Each suggestion carries a sprite id (the most recent class/skin seen).
        assert!(players.iter().all(|(_, icon, ..)| *icon != 0));
    }

    #[test]
    fn participant_count_filter_matches_standalone_and_grouped_cards() {
        let mut db = CombatDatabase::open_in_memory().unwrap();
        // Standalone: 2-roster and 1-roster fights.
        db.insert_fight(&fight_with_players("Mad Lab", 1_000, &["Alice", "Bob"]))
            .unwrap();
        db.insert_fight(&fight_with_players("Sprite World", 2_000, &["Carol"]))
            .unwrap();
        // Grouped encounter whose two phases share one roster of two: the card's
        // distinct-participant count is 2, not 4.
        let mut p1 = fight_with_players("The Nest", 3_000, &["Dave", "Erin"]);
        p1.encounter_id = Some("dungeon_run".to_string());
        p1.encounter_run_id = Some("run-p".to_string());
        let mut p2 = fight_with_players("The Nest", 40_000, &["Dave", "Erin"]);
        p2.encounter_id = Some("dungeon_run".to_string());
        p2.encounter_run_id = Some("run-p".to_string());
        db.insert_fight(&p1).unwrap();
        db.insert_fight(&p2).unwrap();

        // Two-participant cards: the Mad Lab standalone plus the grouped run.
        let q = FightQuery {
            participant_count: Some(2),
            ..Default::default()
        };
        let list = db.list_fights(&q, 50).unwrap();
        assert_eq!(list.len(), 2);
        assert_eq!(db.selections_matching(&q).unwrap().len(), 2);

        // One-participant cards: only the Sprite World standalone.
        let q = FightQuery {
            participant_count: Some(1),
            ..Default::default()
        };
        let list = db.list_fights(&q, 50).unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].dungeon, "Sprite World");

        // A count that never occurs matches nothing.
        let q = FightQuery {
            participant_count: Some(4),
            ..Default::default()
        };
        assert_eq!(db.list_fights(&q, 50).unwrap().len(), 0);

        // Distinct-count suggestions expose exactly the counts that exist.
        let counts = db.distinct_participant_counts().unwrap();
        assert_eq!(counts, vec![1, 2]);
    }

    /// A Cultist Hideout phase fight with a given boss type, run id and killed.
    fn phase_fight(
        boss_type: i32,
        name: &str,
        run: &str,
        started: i64,
        killed: bool,
    ) -> CompletedFight {
        let mut f = sample_fight();
        f.dungeon = "Cultist Hideout".to_string();
        f.boss_object_type = boss_type;
        f.boss_name = name.to_string();
        f.started_at = started;
        f.ended_at = started + 30_000;
        f.killed = killed;
        f.encounter_id = Some("cultist_hideout".to_string());
        f.encounter_run_id = Some(run.to_string());
        f
    }

    fn o3_participant(
        object_id: i32,
        name: &str,
        is_local: bool,
        end_status: ParticipantEndStatus,
    ) -> FightParticipant {
        FightParticipant {
            object_id,
            object_type: 0x0321,
            skin_id: 0,
            tex1: 0,
            tex2: 0,
            name: name.to_string(),
            equipment: [0, 0, 0, 0],
            equipment_enchants: Default::default(),
            damage: 1_000,
            hits: 10,
            is_local,
            provenance: DamageProvenance::Observed,
            end_status,
            pet: None,
            damage_taken: None,
            damage_taken_provenance: DamageTakenProvenance::Observed,
            damage_blocked: None,
            guarded_damage: None,
            guarded_hits: None,
            summon_damage: 0,
            summon_hits: 0,
            summons: Vec::new(),
            weapons: Vec::new(),
            packet_damage: 0,
            packet_hits: 0,
            damage_taken_hits: None,
        }
    }

    fn o3_fight(
        boss_type: i32,
        name: &str,
        started: i64,
        killed: bool,
        participants: Vec<FightParticipant>,
    ) -> CompletedFight {
        let mut f = sample_fight();
        f.dungeon = "Oryx's Sanctuary".to_string();
        f.boss_object_type = boss_type;
        f.boss_name = name.to_string();
        f.started_at = started;
        f.ended_at = started + 30_000;
        f.killed = killed;
        f.encounter_id = Some("o3_oryx".to_string());
        f.encounter_run_id = Some("run-o3".to_string());
        f.participants = participants;
        f
    }

    #[test]
    fn phase_participants_inherit_main_boss_status_245() {
        let mut db = CombatDatabase::open_in_memory().unwrap();
        // The Messengers aux phase finalizes ~15s after Oryx dies, so its roster
        // wrongly flags still-present players as Nexused.
        db.insert_fight(&o3_fight(
            45365,
            "Messengers",
            1_000,
            false,
            vec![
                o3_participant(700, "Bob", false, ParticipantEndStatus::Nexused),
                o3_participant(701, "Carol", false, ParticipantEndStatus::Nexused),
                o3_participant(702, "Dave", false, ParticipantEndStatus::Nexused),
            ],
        ))
        .unwrap();
        // Anchor (Oryx the Mad God 3): the authoritative fates at the boss kill.
        db.insert_fight(&o3_fight(
            45363,
            "Oryx the Mad God",
            2_000,
            true,
            vec![
                o3_participant(700, "Bob", false, ParticipantEndStatus::Present),
                o3_participant(
                    701,
                    "Carol",
                    false,
                    ParticipantEndStatus::Died { grave_type: 1830 },
                ),
            ],
        ))
        .unwrap();

        let enc = db.encounter_detail("run-o3").unwrap().unwrap();
        let messengers = enc
            .phases
            .iter()
            .find(|p| p.boss_object_type == 45365)
            .expect("messengers phase");

        // Bob was present at the boss kill -> the Messengers phase must not show
        // him as Nexused.
        let bob = messengers
            .participants
            .iter()
            .find(|p| p.name == "Bob")
            .unwrap();
        assert!(
            matches!(bob.end_status, ParticipantEndStatus::Present),
            "Bob should inherit the main boss Present status, got {:?}",
            bob.end_status,
        );
        // Carol died to the boss -> Died wins everywhere.
        let carol = messengers
            .participants
            .iter()
            .find(|p| p.name == "Carol")
            .unwrap();
        assert!(
            matches!(carol.end_status, ParticipantEndStatus::Died { .. }),
            "Carol should inherit the main boss Died status, got {:?}",
            carol.end_status,
        );
        // Dave never reached the boss (absent from the anchor) -> keeps his
        // raw aux status (Nexused) since there is no boss-phase evidence.
        let dave = messengers
            .participants
            .iter()
            .find(|p| p.name == "Dave")
            .unwrap();
        assert!(
            matches!(dave.end_status, ParticipantEndStatus::Nexused),
            "Dave has no anchor evidence and should stay Nexused, got {:?}",
            dave.end_status,
        );
    }

    #[test]
    fn miniboss_phase_keeps_present_when_player_dies_at_later_boss_245() {
        let mut db = CombatDatabase::open_in_memory().unwrap();
        // Chancellor Dammah is a real miniboss fought BEFORE Oryx in the same run.
        // Players complete it (Present), then some nexus/die at Oryx later. The
        // miniboss phase must keep its own Present fate -- the later anchor status
        // must NOT bleed backward into a sequential earlier phase.
        db.insert_fight(&o3_fight(
            9635,
            "Chancellor Dammah",
            1_000,
            true,
            vec![
                o3_participant(700, "Bob", false, ParticipantEndStatus::Present),
                o3_participant(701, "Carol", false, ParticipantEndStatus::Present),
            ],
        ))
        .unwrap();
        db.insert_fight(&o3_fight(
            45363,
            "Oryx the Mad God",
            2_000,
            true,
            vec![
                o3_participant(700, "Bob", false, ParticipantEndStatus::Nexused),
                o3_participant(
                    701,
                    "Carol",
                    false,
                    ParticipantEndStatus::Died { grave_type: 1830 },
                ),
            ],
        ))
        .unwrap();

        let enc = db.encounter_detail("run-o3").unwrap().unwrap();
        let dammah = enc
            .phases
            .iter()
            .find(|p| p.boss_object_type == 9635)
            .expect("dammah phase");
        for name in ["Bob", "Carol"] {
            let p = dammah.participants.iter().find(|p| p.name == name).unwrap();
            assert!(
                matches!(p.end_status, ParticipantEndStatus::Present),
                "{name} completed the miniboss and must stay Present there, got {:?}",
                p.end_status,
            );
        }
    }

    #[test]
    fn all_aux_encounter_keeps_present_status_245() {
        let mut db = CombatDatabase::open_in_memory().unwrap();
        // An all-aux run (no real boss recorded): two Messenger sub-fights, one of
        // which finalizes late and wrongly flags the player Nexused. The picked
        // anchor is an aux row, so we must fall back to the combined roster and
        // keep the player Present -- never downgrade from the late aux phase.
        db.insert_fight(&o3_fight(
            45365,
            "Messengers",
            1_000,
            false,
            vec![o3_participant(
                700,
                "Bob",
                false,
                ParticipantEndStatus::Present,
            )],
        ))
        .unwrap();
        db.insert_fight(&o3_fight(
            45431,
            "Messengers",
            2_000,
            false,
            vec![o3_participant(
                700,
                "Bob",
                false,
                ParticipantEndStatus::Nexused,
            )],
        ))
        .unwrap();

        let enc = db.encounter_detail("run-o3").unwrap().unwrap();
        let phase = enc
            .phases
            .iter()
            .find(|p| crate::assets::aux_target_for_type(p.boss_object_type).is_some())
            .expect("aux phase");
        let bob = phase.participants.iter().find(|p| p.name == "Bob").unwrap();
        assert!(
            matches!(bob.end_status, ParticipantEndStatus::Present),
            "all-aux encounter must not downgrade a present player to Nexused, got {:?}",
            bob.end_status,
        );
    }

    #[test]
    fn boss_phase_inherits_death_from_concurrent_addon_245() {
        let mut db = CombatDatabase::open_in_memory().unwrap();
        // A player dies during the boss's invulnerable add-on phase: the death is
        // captured on the concurrent aux (Messengers) phase, but the boss phase
        // only saw them leave range -> Nexused. The boss card must still show
        // them Died, inheriting the aux death.
        db.insert_fight(&o3_fight(
            45365,
            "Messengers",
            1_000,
            false,
            vec![
                o3_participant(700, "Bob", false, ParticipantEndStatus::Present),
                o3_participant(
                    701,
                    "Carol",
                    false,
                    ParticipantEndStatus::Died { grave_type: 1830 },
                ),
            ],
        ))
        .unwrap();
        db.insert_fight(&o3_fight(
            45363,
            "Oryx the Mad God",
            2_000,
            true,
            vec![
                o3_participant(700, "Bob", false, ParticipantEndStatus::Present),
                o3_participant(701, "Carol", false, ParticipantEndStatus::Nexused),
            ],
        ))
        .unwrap();

        let enc = db.encounter_detail("run-o3").unwrap().unwrap();
        let boss = enc
            .phases
            .iter()
            .find(|p| p.boss_object_type == 45363)
            .expect("boss phase");
        let carol = boss
            .participants
            .iter()
            .find(|p| p.name == "Carol")
            .unwrap();
        assert!(
            matches!(
                carol.end_status,
                ParticipantEndStatus::Died { grave_type: 1830 }
            ),
            "boss phase must inherit Carol's death from the concurrent add-on, got {:?}",
            carol.end_status,
        );
        // Bob never died anywhere -> unaffected.
        let bob = boss.participants.iter().find(|p| p.name == "Bob").unwrap();
        assert!(matches!(bob.end_status, ParticipantEndStatus::Present));
        // The aggregated roster reflects the death too.
        let carol_r = enc.roster.iter().find(|p| p.name == "Carol").unwrap();
        assert!(matches!(
            carol_r.end_status,
            ParticipantEndStatus::Died { .. }
        ));
    }

    #[test]
    fn later_addon_death_does_not_bleed_into_earlier_boss_245() {
        let mut db = CombatDatabase::open_in_memory().unwrap();
        // Treasurer Gemsbok is completed alive, then the run moves on to Oryx.
        // Carol later dies while the O3 Messengers add-on is up. The Messengers
        // death may propagate to the concurrent Oryx phase, but it must not
        // rewrite the already-finished Gemsbok phase: that boss was cleared while
        // Carol was present.
        let mut gemsbok = o3_fight(
            8700,
            "Treasurer Gemsbok",
            1_000,
            true,
            vec![
                o3_participant(700, "Bob", false, ParticipantEndStatus::Present),
                o3_participant(701, "Carol", false, ParticipantEndStatus::Present),
            ],
        );
        gemsbok.ended_at = 5_000;
        db.insert_fight(&gemsbok).unwrap();

        db.insert_fight(&o3_fight(
            45363,
            "Oryx the Mad God",
            10_000,
            true,
            vec![
                o3_participant(700, "Bob", false, ParticipantEndStatus::Present),
                o3_participant(701, "Carol", false, ParticipantEndStatus::Nexused),
            ],
        ))
        .unwrap();
        db.insert_fight(&o3_fight(
            45365,
            "Messengers",
            10_000,
            false,
            vec![
                o3_participant(700, "Bob", false, ParticipantEndStatus::Present),
                o3_participant(
                    701,
                    "Carol",
                    false,
                    ParticipantEndStatus::Died { grave_type: 1830 },
                ),
            ],
        ))
        .unwrap();

        let enc = db.encounter_detail("run-o3").unwrap().unwrap();
        let gemsbok = enc
            .phases
            .iter()
            .find(|p| p.boss_object_type == 8700)
            .expect("gemsbok phase");
        let carol = gemsbok
            .participants
            .iter()
            .find(|p| p.name == "Carol")
            .unwrap();
        assert!(
            matches!(carol.end_status, ParticipantEndStatus::Present),
            "Gemsbok was cleared alive; a later O3 add-on death must not bleed back, got {:?}",
            carol.end_status,
        );

        // The concurrent Oryx phase still inherits the death.
        let oryx = enc
            .phases
            .iter()
            .find(|p| p.boss_object_type == 45363)
            .expect("oryx phase");
        let carol = oryx
            .participants
            .iter()
            .find(|p| p.name == "Carol")
            .unwrap();
        assert!(
            matches!(
                carol.end_status,
                ParticipantEndStatus::Died { grave_type: 1830 }
            ),
            "Oryx overlaps the add-on and must inherit the death, got {:?}",
            carol.end_status,
        );
    }

    #[test]
    fn encounter_phases_group_into_one_summary() {
        let mut db = CombatDatabase::open_in_memory().unwrap();
        // Two cultist phases + the anchor, one standalone unrelated fight.
        db.insert_fight(&phase_fight(45217, "Argus", "run-1", 1_000, true))
            .unwrap();
        db.insert_fight(&phase_fight(45219, "Gaius", "run-1", 40_000, true))
            .unwrap();
        db.insert_fight(&phase_fight(45231, "Malus", "run-1", 80_000, true))
            .unwrap();
        db.insert_fight(&sample_fight()).unwrap();

        let list = db.list_fights(&FightQuery::default(), 50).unwrap();
        // One grouped card + one standalone = 2 rows (not 4).
        assert_eq!(list.len(), 2);
        let group = list.iter().find(|s| s.is_encounter()).unwrap();
        assert_eq!(group.boss_name, "Cultist Hideout"); // dungeon headline
        assert_eq!(group.phase_count, 3);
        assert!(group.killed);
        assert_eq!(
            group.selection(),
            FightSelection::Encounter("run-1".to_string())
        );
        // Group span covers all phases.
        assert_eq!(group.started_at, 1_000);
        assert_eq!(group.ended_at, 80_000 + 30_000);
    }

    #[test]
    fn filtering_by_one_phase_returns_whole_group() {
        let mut db = CombatDatabase::open_in_memory().unwrap();
        db.insert_fight(&phase_fight(45217, "Argus", "run-1", 1_000, true))
            .unwrap();
        db.insert_fight(&phase_fight(45231, "Malus", "run-1", 80_000, true))
            .unwrap();

        // Searching a non-anchor phase name still yields the whole encounter.
        let q = FightQuery {
            text: Some("argus".into()),
            ..Default::default()
        };
        let list = db.list_fights(&q, 50).unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].phase_count, 2);
        // Searching the canonical name also works.
        let q = FightQuery {
            text: Some("malus".into()),
            ..Default::default()
        };
        assert_eq!(db.list_fights(&q, 50).unwrap().len(), 1);
    }

    #[test]
    fn grouped_list_filters_before_applying_limit() {
        let mut db = CombatDatabase::open_in_memory().unwrap();
        let mut older = phase_fight(45231, "Malus", "run-old", 1_000, true);
        older.local_char_id = 1;
        let mut newer = phase_fight(45231, "Malus", "run-new", 10_000, true);
        newer.local_char_id = 2;
        db.insert_fight(&older).unwrap();
        db.insert_fight(&newer).unwrap();

        // The newest run does not belong to character 1. The filter must run
        // before the list limit so the older matching run is still returned.
        let q = FightQuery {
            char_id: Some(1),
            ..Default::default()
        };
        let list = db.list_fights(&q, 1).unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].encounter_run_id.as_deref(), Some("run-old"));
    }

    #[test]
    fn backfill_leaves_ambiguous_legacy_fights_standalone() {
        let mut db = CombatDatabase::open_in_memory().unwrap();
        let mut first = sample_fight();
        first.dungeon = "Cultist Hideout".to_string();
        first.boss_object_type = 45217;
        first.boss_name = "Argus".to_string();
        first.local_char_id = 0;
        first.map_seed = 0;
        let mut second = first.clone();
        second.boss_object_type = 45231;
        second.boss_name = "Malus".to_string();
        second.started_at = 2_000;
        second.ended_at = 3_000;
        db.insert_fight(&first).unwrap();
        db.insert_fight(&second).unwrap();

        db.backfill_encounter_runs().unwrap();

        assert_eq!(
            db.conn
                .query_row("SELECT COUNT(*) FROM encounter_runs", [], |row| row
                    .get::<_, i64>(0))
                .unwrap(),
            0
        );
        assert_eq!(db.list_fights(&FightQuery::default(), 10).unwrap().len(), 2);
    }

    #[test]
    fn v5_to_v6_repairs_unsafe_backfill_merges() {
        let mut db = CombatDatabase::open_in_memory().unwrap();
        let mut first = phase_fight(45217, "Argus", "bf-cultist_hideout-3e8", 1_000, true);
        first.local_char_id = 1;
        first.map_seed = 42;
        let mut second = phase_fight(45231, "Malus", "bf-cultist_hideout-3e8", 2_000, true);
        second.local_char_id = 2;
        second.map_seed = 42;
        db.insert_fight(&first).unwrap();
        db.insert_fight(&second).unwrap();
        db.conn.execute_batch("PRAGMA user_version = 5").unwrap();

        db.initialize(None).unwrap();
        finish_recurring_repairs(&mut db, None);

        assert_eq!(
            db.conn
                .query_row("SELECT COUNT(*) FROM encounter_runs", [], |row| row
                    .get::<_, i64>(0))
                .unwrap(),
            2
        );
        assert_eq!(
            db.conn
                .query_row(
                    "SELECT COUNT(*) FROM fights WHERE encounter_run_id LIKE 'bf-%'",
                    [],
                    |row| row.get::<_, i64>(0),
                )
                .unwrap(),
            0
        );
    }

    #[test]
    fn encounter_detail_aggregates_roster_and_deletes() {
        let mut db = CombatDatabase::open_in_memory().unwrap();
        db.insert_fight(&phase_fight(45217, "Argus", "run-1", 1_000, true))
            .unwrap();
        db.insert_fight(&phase_fight(45231, "Malus", "run-1", 80_000, true))
            .unwrap();

        let enc = db.encounter_detail("run-1").unwrap().unwrap();
        assert_eq!(enc.display_name, "Cultist Hideout");
        assert_eq!(enc.phases.len(), 2);
        // Each sample phase has Alice (200k) + local You; summed across 2 phases.
        let alice = enc.roster.iter().find(|p| p.name == "Alice").unwrap();
        assert_eq!(alice.damage, 400_000);
        let me = enc.roster.iter().find(|p| p.is_local).unwrap();
        // Both phases SelfPending -> reduced to SelfPending.
        assert_eq!(me.provenance, DamageProvenance::SelfPending);
        // Active duration excludes the gap between phases.
        assert_eq!(enc.active_duration_ms(), 60_000);

        // Deleting the run cascades to all phases + participants.
        db.delete_selection(&FightSelection::Encounter("run-1".to_string()))
            .unwrap();
        assert_eq!(db.fight_count().unwrap(), 0);
        assert!(db.encounter_detail("run-1").unwrap().is_none());
    }

    #[test]
    fn total_dungeon_time_from_entry_and_active_excludes_addons() {
        let mut db = CombatDatabase::open_in_memory().unwrap();
        // Main boss: entered the dungeon at t=1000, fought from 10s to 40s.
        let mut boss = grouped_fight(
            "The Nest",
            4000,
            "Killer Bee Queen",
            "run-z",
            10_000,
            true,
            100_000,
        );
        boss.dungeon_entered_at = Some(1_000);
        // Aggregated add-on row (aux) overlapping the boss fight: must be excluded
        // from active combat time and never push active past total dungeon time.
        let mut addon = grouped_fight(
            "The Nest",
            53018,
            "Orb of Chaos",
            "run-z",
            12_000,
            true,
            20_000,
        );
        addon.dungeon_entered_at = Some(1_000);
        db.insert_fight(&boss).unwrap();
        db.insert_fight(&addon).unwrap();

        let enc = db.encounter_detail("run-z").unwrap().unwrap();
        // Active counts only the big boss interval (30s); the add-on is excluded.
        assert_eq!(enc.active_duration_ms(), 30_000);
        // Total spans from dungeon entry to the final boss death.
        assert_eq!(enc.total_dungeon_ms(), enc.ended_at - 1_000);
        assert!(enc.active_duration_ms() <= enc.total_dungeon_ms());
    }

    #[test]
    fn total_dungeon_time_falls_back_to_phase_start_for_legacy_rows() {
        let mut db = CombatDatabase::open_in_memory().unwrap();
        // Legacy row with no recorded dungeon entry: total falls back to the
        // earliest phase start (old behavior).
        db.insert_fight(&grouped_fight(
            "The Nest",
            4000,
            "Killer Bee Queen",
            "run-l",
            10_000,
            true,
            100_000,
        ))
        .unwrap();
        let enc = db.encounter_detail("run-l").unwrap().unwrap();
        assert_eq!(enc.total_dungeon_ms(), enc.ended_at - enc.started_at);
    }

    #[test]
    fn royal_crabs_collapse_into_one_phase() {
        let mut db = CombatDatabase::open_in_memory().unwrap();
        // Crab Sovereign anchor + several Royal Crab (51073) adds recorded as
        // separate historical rows must fold into a single Royal Crab phase with
        // summed HP, while the anchor stays its own phase.
        db.insert_fight(&grouped_fight(
            "Realm",
            51072,
            "Crab Sovereign",
            "run-c",
            1_000,
            true,
            149_250,
        ))
        .unwrap();
        db.insert_fight(&grouped_fight(
            "Realm",
            51073,
            "Royal Crab",
            "run-c",
            2_000,
            true,
            16_152,
        ))
        .unwrap();
        db.insert_fight(&grouped_fight(
            "Realm",
            51073,
            "Royal Crab",
            "run-c",
            3_000,
            true,
            15_080,
        ))
        .unwrap();
        db.insert_fight(&grouped_fight(
            "Realm",
            51073,
            "Royal Crab",
            "run-c",
            4_000,
            true,
            18_297,
        ))
        .unwrap();

        let enc = db.encounter_detail("run-c").unwrap().unwrap();
        // Sovereign + one merged Royal Crab row = 2 phases (not 4).
        assert_eq!(enc.phases.len(), 2);
        let crab = enc
            .phases
            .iter()
            .find(|p| p.boss_object_type == 51073)
            .expect("merged royal crab phase");
        assert_eq!(crab.boss_name, "Royal Crab");
        // Summed max HP across the three crabs.
        assert_eq!(crab.boss_max_hp, 16_152 + 15_080 + 18_297);
        assert!(crab.killed);
        // Roster totals are unchanged by the collapse.
        assert_eq!(enc.display_name, "Crab Sovereign");
    }

    fn grouped_fight(
        dungeon: &str,
        boss_type: i32,
        name: &str,
        run: &str,
        started: i64,
        killed: bool,
        max_hp: i32,
    ) -> CompletedFight {
        let mut f = sample_fight();
        f.dungeon = dungeon.to_string();
        f.boss_object_type = boss_type;
        f.boss_name = name.to_string();
        f.started_at = started;
        f.ended_at = started + 30_000;
        f.killed = killed;
        f.boss_max_hp = max_hp;
        f.boss_start_hp = max_hp;
        f.encounter_id = Some("dungeon_run".to_string());
        f.encounter_run_id = Some(run.to_string());
        f
    }

    #[test]
    fn legacy_megamoth_completes_only_when_final_form_killed() {
        // The three self-destructing forms share one dungeon-instance run. The
        // earlier forms (Larva 52662, Mammoth 52663) are killed=false; only the
        // final Murderous Megamoth (52665) decides completion.
        let mut db = CombatDatabase::open_in_memory().unwrap();
        db.insert_fight(&grouped_fight(
            "Legacy Woodland Labyrinth",
            52662,
            "Retro Megamoth Larva",
            "wl-a",
            1_000,
            false,
            124_920,
        ))
        .unwrap();
        db.insert_fight(&grouped_fight(
            "Legacy Woodland Labyrinth",
            52663,
            "Retro Mammoth Megamoth",
            "wl-a",
            30_000,
            false,
            124_920,
        ))
        .unwrap();
        // No final form yet (player nexused mid-fight) -> the card is Escaped.
        let list = db.list_fights(&FightQuery::default(), 50).unwrap();
        assert_eq!(list.len(), 1);
        assert!(!list[0].killed, "no Murderous Megamoth kill -> Escaped");

        // The final form dies -> the whole grouped card is Completed and anchors
        // on the Murderous Megamoth.
        db.insert_fight(&grouped_fight(
            "Legacy Woodland Labyrinth",
            52665,
            "Retro Murderous Megamoth",
            "wl-a",
            60_000,
            true,
            83_280,
        ))
        .unwrap();
        let list = db.list_fights(&FightQuery::default(), 50).unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].boss_object_type, 52665);
        assert!(list[0].killed, "Murderous Megamoth killed -> Completed");
    }

    #[test]
    fn legacy_megamoth_escaped_even_if_intermediate_form_scored_killed() {
        // Guard: an intermediate form stored as killed=true (e.g. a rare
        // transition scored as a kill) must NOT complete the card when the final
        // Murderous Megamoth never died.
        let mut db = CombatDatabase::open_in_memory().unwrap();
        db.insert_fight(&grouped_fight(
            "Legacy Woodland Labyrinth",
            52662,
            "Retro Megamoth Larva",
            "wl-b",
            1_000,
            true,
            124_920,
        ))
        .unwrap();
        db.insert_fight(&grouped_fight(
            "Legacy Woodland Labyrinth",
            52663,
            "Retro Mammoth Megamoth",
            "wl-b",
            30_000,
            true,
            124_920,
        ))
        .unwrap();
        let list = db.list_fights(&FightQuery::default(), 50).unwrap();
        assert_eq!(list.len(), 1);
        assert!(
            !list[0].killed,
            "final form absent -> Escaped despite killed intermediates"
        );
    }

    #[test]
    fn dungeon_instance_groups_all_bosses_under_dungeon_name() {
        let mut db = CombatDatabase::open_in_memory().unwrap();
        // Two unrelated bosses of one instance share the run id (as the tracker
        // tags them live). They fold into one card headlined by the dungeon.
        db.insert_fight(&grouped_fight(
            "The Nest",
            4000,
            "Killer Bee Queen",
            "run-x",
            1_000,
            true,
            112_500,
        ))
        .unwrap();
        db.insert_fight(&grouped_fight(
            "The Nest",
            4001,
            "Some Miniboss",
            "run-x",
            40_000,
            true,
            50_000,
        ))
        .unwrap();

        let list = db.list_fights(&FightQuery::default(), 50).unwrap();
        assert_eq!(list.len(), 1);
        let g = &list[0];
        assert!(g.is_encounter());
        assert_eq!(g.boss_name, "The Nest");
        assert_eq!(g.phase_count, 2);
        assert!(g.killed);
    }

    #[test]
    fn aux_summary_never_hijacks_the_anchor() {
        let mut db = CombatDatabase::open_in_memory().unwrap();
        // A Killer Bee Nest (aux repr 4280) is a 400k damage-summary with
        // killed=false; the Queen is the real boss. Header/icon + completion must
        // come from the Queen, not the bigger-HP aux row.
        db.insert_fight(&grouped_fight(
            "The Nest",
            4280,
            "Yellow Killer Bee Nest",
            "run-y",
            1_000,
            false,
            400_000,
        ))
        .unwrap();
        db.insert_fight(&grouped_fight(
            "The Nest",
            4000,
            "Killer Bee Queen",
            "run-y",
            30_000,
            true,
            112_500,
        ))
        .unwrap();

        let list = db.list_fights(&FightQuery::default(), 50).unwrap();
        assert_eq!(list.len(), 1);
        let g = &list[0];
        assert_eq!(g.boss_object_type, 4000); // the Queen, not the 400k nest
        assert_eq!(g.boss_max_hp, 112_500);
        assert!(g.killed); // Queen killed -> run counts as complete
    }

    #[test]
    fn realm_encounter_headlined_by_encounter_name() {
        let mut db = CombatDatabase::open_in_memory().unwrap();
        // World's Oyster (34538) fought in the open Realm with its Pearl summary
        // (aux 34546). The card is titled by the encounter, not "Realm".
        db.insert_fight(&grouped_fight(
            "Realm",
            34546,
            "World's Pearl",
            "run-o",
            1_000,
            false,
            90_000,
        ))
        .unwrap();
        db.insert_fight(&grouped_fight(
            "Realm",
            34538,
            "World's Oyster",
            "run-o",
            5_000,
            true,
            250_000,
        ))
        .unwrap();

        let list = db.list_fights(&FightQuery::default(), 50).unwrap();
        assert_eq!(list.len(), 1);
        let g = &list[0];
        assert_eq!(g.boss_name, "World's Oyster");
        assert_eq!(g.boss_object_type, 34538); // anchor is the Oyster, not the Pearl
        assert!(g.killed);
    }

    #[test]
    fn syndicate_mercenary_never_hijacks_the_anchor() {
        let mut db = CombatDatabase::open_in_memory().unwrap();
        // The Hive's Queen Bee (4000 stand-in name) is the real boss; a Syndicate
        // Takeover mercenary (Pirate Queen Ramm, 49708) spawns and dies *after*
        // the Queen. The portrait/anchor must stay the Queen, though the boss
        // line still lists both.
        db.insert_fight(&grouped_fight(
            "The Hive",
            4000,
            "Queen Bee",
            "run-hive",
            1_000,
            true,
            90_000,
        ))
        .unwrap();
        db.insert_fight(&grouped_fight(
            "The Hive",
            49708,
            "Pirate Queen Ramm",
            "run-hive",
            30_000,
            true,
            200_000,
        ))
        .unwrap();

        let list = db.list_fights(&FightQuery::default(), 50).unwrap();
        assert_eq!(list.len(), 1);
        let g = &list[0];
        assert_eq!(
            g.boss_object_type, 4000,
            "Queen anchors the card, not the mercenary"
        );
        assert_eq!(g.boss_name, "The Hive");
        let names: Vec<&str> = g.killed_bosses.iter().map(|(_, n)| n.as_str()).collect();
        assert!(names.contains(&"Queen Bee"));
        assert!(names.contains(&"Pirate Queen Ramm"));
    }

    #[test]
    fn dimitus_never_hijacks_the_anchor() {
        let mut db = CombatDatabase::open_in_memory().unwrap();
        // Dimitus (8813) spawns after the dungeon boss dies; it must not headline.
        db.insert_fight(&grouped_fight(
            "Davy Jones' Locker",
            1900,
            "Davy Jones",
            "run-dim",
            1_000,
            true,
            100_000,
        ))
        .unwrap();
        db.insert_fight(&grouped_fight(
            "Davy Jones' Locker",
            8813,
            "Dimitus",
            "run-dim",
            40_000,
            true,
            300_000,
        ))
        .unwrap();

        let list = db.list_fights(&FightQuery::default(), 50).unwrap();
        let g = &list[0];
        assert_eq!(
            g.boss_object_type, 1900,
            "the dungeon boss anchors over Dimitus"
        );
    }

    #[test]
    fn killer_bee_nest_killed_if_any_beehemoth() {
        let mut db = CombatDatabase::open_in_memory().unwrap();
        // The event hive (4312) despawns un-killed but a Beehemoth (4324) dies;
        // the card counts as killed and keeps the hive as its icon anchor.
        db.insert_fight(&grouped_fight(
            "Realm",
            4312,
            "Killer Bee Nest",
            "run-b",
            1_000,
            false,
            200_000,
        ))
        .unwrap();
        db.insert_fight(&grouped_fight(
            "Realm",
            4324,
            "Yellow Beehemoth",
            "run-b",
            5_000,
            true,
            60_000,
        ))
        .unwrap();

        let list = db.list_fights(&FightQuery::default(), 50).unwrap();
        let g = &list[0];
        assert_eq!(g.boss_name, "Killer Bee Nest");
        assert_eq!(g.boss_object_type, 4312); // hive is the declared anchor icon
        assert!(g.killed, "any Beehemoth kill completes the nest");
    }

    #[test]
    fn pentaract_towers_group_and_complete_on_any_tower() {
        let mut db = CombatDatabase::open_in_memory().unwrap();
        // Two towers as separate rows in one Pentaract card; one killed -> done.
        db.insert_fight(&grouped_fight(
            "Realm",
            22018,
            "Pentaract Tower",
            "run-p",
            1_000,
            false,
            40_000,
        ))
        .unwrap();
        db.insert_fight(&grouped_fight(
            "Realm",
            22018,
            "Pentaract Tower",
            "run-p",
            2_000,
            true,
            40_000,
        ))
        .unwrap();

        let list = db.list_fights(&FightQuery::default(), 50).unwrap();
        let g = &list[0];
        assert_eq!(g.boss_name, "Pentaract");
        assert_eq!(g.phase_count, 2);
        assert!(g.killed);
    }

    #[test]
    fn assembled_giant_completes_on_any_part() {
        let mut db = CombatDatabase::open_in_memory().unwrap();
        // Head killed but Body escaped -> the card still completes, because the
        // encounter is killed when any of its parts was killed.
        db.insert_fight(&grouped_fight(
            "Realm",
            34480,
            "Assembled Giant",
            "run-g",
            1_000,
            true,
            50_000,
        ))
        .unwrap();
        db.insert_fight(&grouped_fight(
            "Realm",
            34485,
            "Assembled Giant",
            "run-g",
            5_000,
            false,
            120_000,
        ))
        .unwrap();

        let list = db.list_fights(&FightQuery::default(), 50).unwrap();
        let g = &list[0];
        assert_eq!(g.boss_name, "Assembled Giant");
        assert_eq!(g.boss_object_type, 34485); // Body anchor drives the icon
        assert!(g.killed, "card completes when any part was killed");
    }

    #[test]
    fn flying_behemoth_egg_never_hijacks_anchor() {
        let mut db = CombatDatabase::open_in_memory().unwrap();
        // The Egg (20799) ends later than the Behemoth (20744) but must not become
        // the anchor icon/completion: the declared anchor is the Behemoth.
        db.insert_fight(&grouped_fight(
            "Realm",
            20744,
            "Flying Behemoth",
            "run-f",
            1_000,
            true,
            300_000,
        ))
        .unwrap();
        db.insert_fight(&grouped_fight(
            "Realm",
            20799,
            "Behemoth's Egg",
            "run-f",
            40_000,
            true,
            80_000,
        ))
        .unwrap();

        let list = db.list_fights(&FightQuery::default(), 50).unwrap();
        let g = &list[0];
        assert_eq!(g.boss_name, "Flying Behemoth");
        assert_eq!(g.boss_object_type, 20744); // Behemoth, not the later-ending Egg
        assert!(g.killed);
    }

    #[test]
    fn v4_to_v5_regroups_history_by_dungeon_instance() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            r#"
            CREATE TABLE fights (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                started_at INTEGER NOT NULL, ended_at INTEGER NOT NULL,
                dungeon TEXT NOT NULL, map_seed INTEGER NOT NULL,
                boss_object_type INTEGER NOT NULL, boss_name TEXT NOT NULL,
                boss_max_hp INTEGER NOT NULL, boss_start_hp INTEGER NOT NULL,
                local_object_id INTEGER NOT NULL,
                local_char_id INTEGER NOT NULL DEFAULT 0, killed INTEGER NOT NULL,
                encounter_id TEXT, encounter_run_id TEXT
            );
            CREATE TABLE encounter_runs (
                run_id TEXT PRIMARY KEY, encounter_id TEXT NOT NULL, dungeon TEXT NOT NULL,
                started_at INTEGER NOT NULL, ended_at INTEGER NOT NULL, killed INTEGER NOT NULL DEFAULT 0
            );
            CREATE TABLE fight_participants (
                id INTEGER PRIMARY KEY AUTOINCREMENT, fight_id INTEGER NOT NULL,
                object_id INTEGER NOT NULL, object_type INTEGER NOT NULL, name TEXT NOT NULL,
                equip0 INTEGER NOT NULL, equip1 INTEGER NOT NULL,
                equip2 INTEGER NOT NULL, equip3 INTEGER NOT NULL, enchants TEXT,
                damage INTEGER NOT NULL, hits INTEGER NOT NULL,
                is_local INTEGER NOT NULL, provenance TEXT NOT NULL
            );
            -- Two curated encounters from ONE instance (same char+seed, contiguous).
            INSERT INTO fights (started_at, ended_at, dungeon, map_seed, boss_object_type,
              boss_name, boss_max_hp, boss_start_hp, local_object_id, local_char_id, killed,
              encounter_id, encounter_run_id)
              VALUES (1000, 2000, 'Oryx''s Sanctuary', 5, 6622, 'Leucoryx', 100, 100, 1, 9, 1,
                      'o3_leucoryx', 'bf-o3_leucoryx-3e8');
            INSERT INTO fights (started_at, ended_at, dungeon, map_seed, boss_object_type,
              boss_name, boss_max_hp, boss_start_hp, local_object_id, local_char_id, killed,
              encounter_id, encounter_run_id)
              VALUES (3000, 4000, 'Oryx''s Sanctuary', 5, 45363, 'Oryx 3', 200, 200, 1, 9, 1,
                      'o3_oryx', 'bf-o3_oryx-bb8');
            INSERT INTO encounter_runs VALUES ('bf-o3_leucoryx-3e8','o3_leucoryx','Oryx''s Sanctuary',1000,2000,1);
            INSERT INTO encounter_runs VALUES ('bf-o3_oryx-bb8','o3_oryx','Oryx''s Sanctuary',3000,4000,1);
            -- Weak-evidence fight (char 0) in a groupable dungeon stays standalone.
            INSERT INTO fights (started_at, ended_at, dungeon, map_seed, boss_object_type,
              boss_name, boss_max_hp, boss_start_hp, local_object_id, local_char_id, killed,
              encounter_id, encounter_run_id)
              VALUES (9000, 9500, 'Mad Lab', 7, 500, 'Legacy', 50, 50, 1, 0, 1, NULL, NULL);
            PRAGMA user_version = 4;
            "#,
        )
        .unwrap();

        let mut db = CombatDatabase {
            conn,
            loot_reader: None,
            boss_mark_ids_json: None,
        };
        db.initialize(None).unwrap();
        finish_recurring_repairs(&mut db, None);
        let version: i32 = db
            .conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(version, SCHEMA_VERSION);

        // The two curated encounters merged into ONE dungeon-instance run.
        let runs: i64 = db
            .conn
            .query_row("SELECT COUNT(*) FROM encounter_runs", [], |r| r.get(0))
            .unwrap();
        assert_eq!(runs, 1);

        let list = db.list_fights(&FightQuery::default(), 50).unwrap();
        let group = list.iter().find(|s| s.is_encounter()).unwrap();
        assert_eq!(group.boss_name, "Oryx's Sanctuary");
        assert_eq!(group.phase_count, 2);
        // Anchor = last real boss of the run = Oryx 3.
        assert_eq!(group.boss_object_type, 45363);
        // The weak-evidence Mad Lab fight remains standalone.
        let standalone = list.iter().find(|s| !s.is_encounter()).unwrap();
        assert_eq!(standalone.boss_name, "Legacy");
    }

    #[test]
    fn v4_to_v5_never_merges_distinct_live_runs() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            r#"
            CREATE TABLE fights (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                started_at INTEGER NOT NULL, ended_at INTEGER NOT NULL,
                dungeon TEXT NOT NULL, map_seed INTEGER NOT NULL,
                boss_object_type INTEGER NOT NULL, boss_name TEXT NOT NULL,
                boss_max_hp INTEGER NOT NULL, boss_start_hp INTEGER NOT NULL,
                local_object_id INTEGER NOT NULL,
                local_char_id INTEGER NOT NULL DEFAULT 0, killed INTEGER NOT NULL,
                encounter_id TEXT, encounter_run_id TEXT
            );
            CREATE TABLE encounter_runs (
                run_id TEXT PRIMARY KEY, encounter_id TEXT NOT NULL, dungeon TEXT NOT NULL,
                started_at INTEGER NOT NULL, ended_at INTEGER NOT NULL, killed INTEGER NOT NULL DEFAULT 0
            );
            CREATE TABLE fight_participants (
                id INTEGER PRIMARY KEY AUTOINCREMENT, fight_id INTEGER NOT NULL,
                object_id INTEGER NOT NULL, object_type INTEGER NOT NULL, name TEXT NOT NULL,
                equip0 INTEGER NOT NULL, equip1 INTEGER NOT NULL,
                equip2 INTEGER NOT NULL, equip3 INTEGER NOT NULL, enchants TEXT,
                damage INTEGER NOT NULL, hits INTEGER NOT NULL,
                is_local INTEGER NOT NULL, provenance TEXT NOT NULL
            );
            -- Two DISTINCT live runs (same char+seed, recycled within 30 min).
            INSERT INTO fights (started_at, ended_at, dungeon, map_seed, boss_object_type,
              boss_name, boss_max_hp, boss_start_hp, local_object_id, local_char_id, killed,
              encounter_id, encounter_run_id)
              VALUES (1000, 2000, 'The Nest', 5, 100, 'Queen A', 100, 100, 1, 9, 1,
                      'dungeon_run', '0000000000000001-1');
            INSERT INTO fights (started_at, ended_at, dungeon, map_seed, boss_object_type,
              boss_name, boss_max_hp, boss_start_hp, local_object_id, local_char_id, killed,
              encounter_id, encounter_run_id)
              VALUES (2500, 3500, 'The Nest', 5, 100, 'Queen B', 100, 100, 1, 9, 1,
                      'dungeon_run', '0000000000000001-2');
            INSERT INTO encounter_runs VALUES ('0000000000000001-1','dungeon_run','The Nest',1000,2000,1);
            INSERT INTO encounter_runs VALUES ('0000000000000001-2','dungeon_run','The Nest',2500,3500,1);
            PRAGMA user_version = 4;
            "#,
        )
        .unwrap();

        let mut db = CombatDatabase {
            conn,
            loot_reader: None,
            boss_mark_ids_json: None,
        };
        db.initialize(None).unwrap();
        finish_recurring_repairs(&mut db, None);

        // The two distinct live instances are NOT merged.
        let runs: i64 = db
            .conn
            .query_row("SELECT COUNT(*) FROM encounter_runs", [], |r| r.get(0))
            .unwrap();
        assert_eq!(runs, 2);
        assert_eq!(db.list_fights(&FightQuery::default(), 50).unwrap().len(), 2);
    }

    #[test]
    fn v2_to_v3_migration_keeps_rows_standalone() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            r#"
            CREATE TABLE fights (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                started_at INTEGER NOT NULL, ended_at INTEGER NOT NULL,
                dungeon TEXT NOT NULL, map_seed INTEGER NOT NULL,
                boss_object_type INTEGER NOT NULL, boss_name TEXT NOT NULL,
                boss_max_hp INTEGER NOT NULL, boss_start_hp INTEGER NOT NULL,
                local_object_id INTEGER NOT NULL,
                local_char_id INTEGER NOT NULL DEFAULT 0, killed INTEGER NOT NULL
            );
            CREATE TABLE fight_participants (
                id INTEGER PRIMARY KEY AUTOINCREMENT, fight_id INTEGER NOT NULL,
                object_id INTEGER NOT NULL, object_type INTEGER NOT NULL, name TEXT NOT NULL,
                equip0 INTEGER NOT NULL, equip1 INTEGER NOT NULL,
                equip2 INTEGER NOT NULL, equip3 INTEGER NOT NULL,
                damage INTEGER NOT NULL, hits INTEGER NOT NULL,
                is_local INTEGER NOT NULL, provenance TEXT NOT NULL
            );
            INSERT INTO fights
              (started_at, ended_at, dungeon, map_seed, boss_object_type, boss_name,
               boss_max_hp, boss_start_hp, local_object_id, local_char_id, killed)
              VALUES (1, 2, 'Old Lab', 7, 100, 'Legacy Boss', 500, 500, 9, 55, 1);
            PRAGMA user_version = 2;
            "#,
        )
        .unwrap();

        let mut db = CombatDatabase {
            conn,
            loot_reader: None,
            boss_mark_ids_json: None,
        };
        db.initialize(None).unwrap();
        finish_recurring_repairs(&mut db, None);
        let version: i32 = db
            .conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(version, SCHEMA_VERSION);

        // A lone dungeon boss now forms a single-phase run but still shows its
        // own name (only multi-boss runs adopt the dungeon headline).
        let list = db.list_fights(&FightQuery::default(), 10).unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].boss_name, "Legacy Boss");
        assert_eq!(list[0].phase_count, 1);
    }

    #[test]
    fn v3_to_v4_migration_hydrates_legacy_participants_with_empty_enchants() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            r#"
            CREATE TABLE fights (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                started_at INTEGER NOT NULL, ended_at INTEGER NOT NULL,
                dungeon TEXT NOT NULL, map_seed INTEGER NOT NULL,
                boss_object_type INTEGER NOT NULL, boss_name TEXT NOT NULL,
                boss_max_hp INTEGER NOT NULL, boss_start_hp INTEGER NOT NULL,
                local_object_id INTEGER NOT NULL,
                local_char_id INTEGER NOT NULL DEFAULT 0, killed INTEGER NOT NULL,
                encounter_id TEXT, encounter_run_id TEXT
            );
            CREATE TABLE encounter_runs (
                run_id TEXT PRIMARY KEY, encounter_id TEXT NOT NULL, dungeon TEXT NOT NULL,
                started_at INTEGER NOT NULL, ended_at INTEGER NOT NULL, killed INTEGER NOT NULL DEFAULT 0
            );
            CREATE TABLE fight_participants (
                id INTEGER PRIMARY KEY AUTOINCREMENT, fight_id INTEGER NOT NULL,
                object_id INTEGER NOT NULL, object_type INTEGER NOT NULL, name TEXT NOT NULL,
                equip0 INTEGER NOT NULL, equip1 INTEGER NOT NULL,
                equip2 INTEGER NOT NULL, equip3 INTEGER NOT NULL,
                damage INTEGER NOT NULL, hits INTEGER NOT NULL,
                is_local INTEGER NOT NULL, provenance TEXT NOT NULL
            );
            INSERT INTO fights
              (started_at, ended_at, dungeon, map_seed, boss_object_type, boss_name,
               boss_max_hp, boss_start_hp, local_object_id, local_char_id, killed)
              VALUES (1, 2, 'Old Lab', 7, 100, 'Legacy Boss', 500, 500, 9, 55, 1);
            INSERT INTO fight_participants
              (fight_id, object_id, object_type, name, equip0, equip1, equip2, equip3,
               damage, hits, is_local, provenance)
              VALUES (1, 42, 0x0321, 'Bob', 1, 2, 3, 4, 5000, 30, 0, 'observed');
            PRAGMA user_version = 3;
            "#,
        )
        .unwrap();

        let mut db = CombatDatabase {
            conn,
            loot_reader: None,
            boss_mark_ids_json: None,
        };
        db.initialize(None).unwrap();
        finish_recurring_repairs(&mut db, None);
        let version: i32 = db
            .conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(version, SCHEMA_VERSION);

        // Legacy participant hydrates with four empty enchant slots (NULL column).
        let detail = db.fight_detail(1).unwrap().unwrap();
        assert_eq!(detail.participants.len(), 1);
        let p = &detail.participants[0];
        assert_eq!(p.name, "Bob");
        assert_eq!(p.equipment, [1, 2, 3, 4]);
        assert_eq!(p.equipment_enchants, <[Vec<u16>; 4]>::default());

        // A fresh insert on the migrated DB persists and reads back enchants.
        let mut cf = sample_fight();
        cf.participants[0].equipment_enchants = [vec![7], vec![], vec![], vec![9, 8]];
        let id = db.insert_fight(&cf).unwrap();
        let round = db.fight_detail(id).unwrap().unwrap();
        assert_eq!(round.participants[0].equipment_enchants[0], vec![7]);
        assert_eq!(round.participants[0].equipment_enchants[3], vec![9, 8]);
    }

    #[test]
    fn enchant_serialization_round_trips() {
        let cases: [[Vec<u16>; 4]; 3] = [
            [vec![1, 2], vec![], vec![3], vec![]],
            Default::default(),
            [vec![], vec![100], vec![], vec![65535]],
        ];
        for c in &cases {
            let s = serialize_enchants(c);
            assert_eq!(&parse_enchants(Some(&s)), c);
        }
        // Legacy NULL / empty hydrate as four empty slots.
        assert_eq!(parse_enchants(None), <[Vec<u16>; 4]>::default());
        assert_eq!(parse_enchants(Some("")), <[Vec<u16>; 4]>::default());
    }

    #[test]
    fn insert_stores_boss_group_and_filters_by_it() {
        let mut db = CombatDatabase::open_in_memory().unwrap();
        // Mad Lab (difficulty 4.0) -> Adept band.
        db.insert_fight(&sample_fight()).unwrap();
        let stored: Option<String> = db
            .conn
            .query_row("SELECT boss_group FROM fights LIMIT 1", [], |r| r.get(0))
            .unwrap();
        assert_eq!(stored.as_deref(), Some("adept"));

        // Filtering by the matching group returns the fight; a different group
        // excludes it.
        let adept = FightQuery {
            groups: Some(vec!["adept".to_string()]),
            ..Default::default()
        };
        assert_eq!(db.list_fights(&adept, 50).unwrap().len(), 1);
        let expert = FightQuery {
            groups: Some(vec!["expert".to_string()]),
            ..Default::default()
        };
        assert_eq!(db.list_fights(&expert, 50).unwrap().len(), 0);
        // Empty group filter is a no-op (returns everything).
        let none = FightQuery {
            groups: Some(vec![]),
            ..Default::default()
        };
        assert_eq!(db.list_fights(&none, 50).unwrap().len(), 1);
    }

    #[test]
    fn v6_to_v7_backfills_boss_group() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            r#"
            CREATE TABLE fights (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                started_at INTEGER NOT NULL, ended_at INTEGER NOT NULL,
                dungeon TEXT NOT NULL, map_seed INTEGER NOT NULL,
                boss_object_type INTEGER NOT NULL, boss_name TEXT NOT NULL,
                boss_max_hp INTEGER NOT NULL, boss_start_hp INTEGER NOT NULL,
                local_object_id INTEGER NOT NULL,
                local_char_id INTEGER NOT NULL DEFAULT 0, killed INTEGER NOT NULL,
                encounter_id TEXT, encounter_run_id TEXT
            );
            CREATE TABLE encounter_runs (
                run_id TEXT PRIMARY KEY, encounter_id TEXT NOT NULL, dungeon TEXT NOT NULL,
                started_at INTEGER NOT NULL, ended_at INTEGER NOT NULL, killed INTEGER NOT NULL DEFAULT 0
            );
            CREATE TABLE fight_participants (
                id INTEGER PRIMARY KEY AUTOINCREMENT, fight_id INTEGER NOT NULL,
                object_id INTEGER NOT NULL, object_type INTEGER NOT NULL, name TEXT NOT NULL,
                equip0 INTEGER NOT NULL, equip1 INTEGER NOT NULL,
                equip2 INTEGER NOT NULL, equip3 INTEGER NOT NULL, enchants TEXT,
                damage INTEGER NOT NULL, hits INTEGER NOT NULL,
                is_local INTEGER NOT NULL, provenance TEXT NOT NULL
            );
            INSERT INTO fights
              (started_at, ended_at, dungeon, map_seed, boss_object_type, boss_name,
               boss_max_hp, boss_start_hp, local_object_id, local_char_id, killed)
              VALUES (1, 2, 'The Shatters', 7, 100, 'The Forgotten King', 500, 500, 9, 55, 1);
            PRAGMA user_version = 6;
            "#,
        )
        .unwrap();

        let mut db = CombatDatabase {
            conn,
            loot_reader: None,
            boss_mark_ids_json: None,
        };
        db.initialize(None).unwrap();
        finish_recurring_repairs(&mut db, None);
        let version: i32 = db
            .conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(version, SCHEMA_VERSION);
        // The Shatters (10.0) backfills to the Exaltation band.
        let group: Option<String> = db
            .conn
            .query_row("SELECT boss_group FROM fights LIMIT 1", [], |r| r.get(0))
            .unwrap();
        assert_eq!(group.as_deref(), Some("exaltation"));
    }

    #[test]
    fn v23_to_v24_purges_mv_non_bosses_and_reclassifies_fishing_loot() {
        let mut db = CombatDatabase {
            conn: Connection::open_in_memory().unwrap(),
            loot_reader: None,
            boss_mark_ids_json: None,
        };
        db.initialize(None).unwrap();
        finish_recurring_repairs(&mut db, None);
        // A Moonlight Village run recorded before the fix: a Challenge Gate and
        // MV Easy Dropper (now curated non-bosses), a dancer, and Fishing Loot.
        db.conn
            .execute_batch(
                r#"
            INSERT INTO encounter_runs (run_id, encounter_id, dungeon, started_at, ended_at, killed)
              VALUES ('mv-1', 'dungeon_run', 'Moonlight Village', 1, 100, 0);
            INSERT INTO fights
              (started_at, ended_at, dungeon, map_seed, boss_object_type, boss_name,
               boss_max_hp, boss_start_hp, local_object_id, local_char_id, killed,
               encounter_run_id, boss_group)
              VALUES
              (1, 100, 'Moonlight Village', 7, 20553, 'Challenge Gate', 500000, 500000, 9, 55, 0, 'mv-1', NULL),
              (2, 10, 'Moonlight Village', 7, 20577, 'MV Easy Dropper', 120000, 120000, 9, 55, 0, 'mv-1', NULL),
              (5, 50, 'Moonlight Village', 7, 20450, 'Sage Genji', 360000, 360000, 9, 55, 0, 'mv-1', NULL),
              (6, 40, 'Moonlight Village', 7, 20789, 'MV Fishing Loot 1', 90000, 90000, 9, 55, 1, 'mv-1', NULL);
            "#,
            )
            .unwrap();
        let gate_id: i64 = db
            .conn
            .query_row(
                "SELECT id FROM fights WHERE boss_object_type = 20553",
                [],
                |r| r.get(0),
            )
            .unwrap();
        db.conn
            .execute(
                "INSERT INTO fight_participants
                 (fight_id, object_id, object_type, name, equip0, equip1, equip2, equip3,
                  damage, hits, is_local, provenance)
                 VALUES (?1, 1, 0, 'Lovens', 0, 0, 0, 0, 100, 5, 1, 'self-computed')",
                params![gate_id],
            )
            .unwrap();

        // Re-run migrations from v23.
        db.conn.execute_batch("PRAGMA user_version = 23").unwrap();
        db.initialize(None).unwrap();
        finish_recurring_repairs(&mut db, None);
        let version: i32 = db
            .conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(version, SCHEMA_VERSION);

        // Gate + Dropper fights and their participants are purged.
        let non_boss: i64 = db
            .conn
            .query_row(
                "SELECT COUNT(*) FROM fights WHERE boss_object_type IN (20553, 20577)",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(non_boss, 0, "curated non-boss fights purged");
        let orphan_parts: i64 = db
            .conn
            .query_row(
                "SELECT COUNT(*) FROM fight_participants WHERE fight_id = ?1",
                params![gate_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(orphan_parts, 0, "purged fight participants removed");

        // The run survives (dancer + fishing remain) and Fishing Loot is a crate.
        let run_exists: i64 = db
            .conn
            .query_row(
                "SELECT COUNT(*) FROM encounter_runs WHERE run_id = 'mv-1'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(run_exists, 1, "run with surviving phases kept");
        // The run span is recomputed from surviving phases (the purged Gate had
        // defined both the earliest start and latest end).
        let (start, end): (i64, i64) = db
            .conn
            .query_row(
                "SELECT started_at, ended_at FROM encounter_runs WHERE run_id = 'mv-1'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(
            (start, end),
            (5, 50),
            "run span recomputed from surviving phases"
        );
        let loot_group: Option<String> = db
            .conn
            .query_row(
                "SELECT boss_group FROM fights WHERE boss_object_type = 20789",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            loot_group.as_deref(),
            Some("treasure_crate"),
            "Fishing Loot reclassified as crate"
        );
    }

    #[test]
    fn v24_to_v25_purges_encounter_minion_spam() {
        let mut db = CombatDatabase {
            conn: Connection::open_in_memory().unwrap(),
            loot_reader: None,
            boss_mark_ids_json: None,
        };
        db.initialize(None).unwrap();
        finish_recurring_repairs(&mut db, None);
        // A Lich King run recorded before the fix: the real boss plus Lich
        // King Grave adds (34587) that were tracked as their own fights, one of
        // which defines the run's earliest start and latest end.
        db.conn
            .execute_batch(
                r#"
            INSERT INTO encounter_runs (run_id, encounter_id, dungeon, started_at, ended_at, killed)
              VALUES ('lk-1', 'dungeon_run', 'Undead Lair', 1, 200, 1);
            INSERT INTO fights
              (started_at, ended_at, dungeon, map_seed, boss_object_type, boss_name,
               boss_max_hp, boss_start_hp, local_object_id, local_char_id, killed,
               encounter_run_id, boss_group)
              VALUES
              (1, 200, 'Undead Lair', 7, 34587, 'Lich King Grave', 5000, 5000, 9, 55, 0, 'lk-1', NULL),
              (30, 30, 'Undead Lair', 7, 34587, 'Lich King Grave', 5000, 5000, 9, 55, 0, 'lk-1', NULL),
              (50, 150, 'Undead Lair', 7, 34584, 'The Lich King', 300000, 300000, 9, 55, 1, 'lk-1', NULL);
            "#,
            )
            .unwrap();
        let grave_id: i64 = db
            .conn
            .query_row(
                "SELECT id FROM fights WHERE boss_object_type = 34587 LIMIT 1",
                [],
                |r| r.get(0),
            )
            .unwrap();
        db.conn
            .execute(
                "INSERT INTO fight_participants
                 (fight_id, object_id, object_type, name, equip0, equip1, equip2, equip3,
                  damage, hits, is_local, provenance)
                 VALUES (?1, 1, 0, 'Lovens', 0, 0, 0, 0, 100, 5, 1, 'self-computed')",
                params![grave_id],
            )
            .unwrap();

        // Re-run migrations from v24.
        db.conn.execute_batch("PRAGMA user_version = 24").unwrap();
        db.initialize(None).unwrap();
        finish_recurring_repairs(&mut db, None);
        let version: i32 = db
            .conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(version, SCHEMA_VERSION);

        // The spam-add fights and their participants are purged.
        let spam: i64 = db
            .conn
            .query_row(
                "SELECT COUNT(*) FROM fights WHERE boss_object_type = 34587",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(spam, 0, "curated non-boss add fights purged");
        let orphan_parts: i64 = db
            .conn
            .query_row(
                "SELECT COUNT(*) FROM fight_participants WHERE fight_id = ?1",
                params![grave_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(orphan_parts, 0, "purged fight participants removed");

        // The run survives (the real boss remains) and its span is recomputed
        // from the surviving phase (the purged add had defined start and end).
        let run_exists: i64 = db
            .conn
            .query_row(
                "SELECT COUNT(*) FROM encounter_runs WHERE run_id = 'lk-1'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(run_exists, 1, "run with surviving boss kept");
        let (start, end): (i64, i64) = db
            .conn
            .query_row(
                "SELECT started_at, ended_at FROM encounter_runs WHERE run_id = 'lk-1'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(
            (start, end),
            (50, 150),
            "run span recomputed from surviving boss"
        );
        // The real boss is untouched.
        let boss: i64 = db
            .conn
            .query_row(
                "SELECT COUNT(*) FROM fights WHERE boss_object_type = 34584",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(boss, 1, "real boss fight preserved");
    }

    #[test]
    fn v28_to_v29_purges_baneserpent_segments() {
        let mut db = CombatDatabase {
            conn: Connection::open_in_memory().unwrap(),
            loot_reader: None,
            boss_mark_ids_json: None,
        };
        db.initialize(None).unwrap();
        finish_recurring_repairs(&mut db, None);
        // A Realm visit recorded before the fix: the real Adult Baneserpent
        // body (34456, killed) plus a spurious head segment (34459) that shares
        // the DisplayId "Adult Baneserpent" but was fought without the body in
        // view and logged as its own Escaped card.
        db.conn
            .execute_batch(
                r#"
            INSERT INTO fights
              (started_at, ended_at, dungeon, map_seed, boss_object_type, boss_name,
               boss_max_hp, boss_start_hp, local_object_id, local_char_id, killed,
               encounter_run_id, boss_group)
              VALUES
              (10, 140, 'Realm', 0, 34459, 'Adult Baneserpent', 90, 90, 9, 55, 0, NULL, NULL),
              (150, 155, 'Realm', 0, 34456, 'Adult Baneserpent', 130, 130, 9, 55, 1, NULL, NULL);
            "#,
            )
            .unwrap();
        let head_id: i64 = db
            .conn
            .query_row(
                "SELECT id FROM fights WHERE boss_object_type = 34459 LIMIT 1",
                [],
                |r| r.get(0),
            )
            .unwrap();
        db.conn
            .execute(
                "INSERT INTO fight_participants
                 (fight_id, object_id, object_type, name, equip0, equip1, equip2, equip3,
                  damage, hits, is_local, provenance)
                 VALUES (?1, 1, 0, 'Lovens', 0, 0, 0, 0, 100, 5, 1, 'self-computed')",
                params![head_id],
            )
            .unwrap();

        // Re-run migrations from v28.
        db.conn.execute_batch("PRAGMA user_version = 28").unwrap();
        db.initialize(None).unwrap();
        finish_recurring_repairs(&mut db, None);
        let version: i32 = db
            .conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(version, SCHEMA_VERSION);

        // Every non-body segment row and its participants are purged.
        let segments: i64 = db
            .conn
            .query_row(
                "SELECT COUNT(*) FROM fights WHERE boss_object_type IN (34457, 34458, 34459, 34467, 34468, 34469, 34474)",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(segments, 0, "Baneserpent segment fights purged");
        let orphan_parts: i64 = db
            .conn
            .query_row(
                "SELECT COUNT(*) FROM fight_participants WHERE fight_id = ?1",
                params![head_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(orphan_parts, 0, "purged segment participants removed");
        // The real body card survives untouched.
        let body: i64 = db
            .conn
            .query_row(
                "SELECT COUNT(*) FROM fights WHERE boss_object_type = 34456",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(body, 1, "Adult Baneserpent body fight preserved");
    }

    #[test]
    fn v37_to_v38_purges_specpen_tutorial_objects() {
        let mut db = CombatDatabase {
            conn: Connection::open_in_memory().unwrap(),
            loot_reader: None,
            boss_mark_ids_json: None,
        };
        db.initialize(None).unwrap();
        finish_recurring_repairs(&mut db, None);
        // A Spectral Penitentiary run recorded before the fix: a CellBranch
        // tutorial object (24456) and an Administration Turret (24061) tracked as
        // spurious cards, plus the real Murcian Overseer boss (23508, killed).
        db.conn
            .execute_batch(
                r#"
            INSERT INTO fights
              (started_at, ended_at, dungeon, map_seed, boss_object_type, boss_name,
               boss_max_hp, boss_start_hp, local_object_id, local_char_id, killed,
               encounter_run_id, boss_group)
              VALUES
              (10, 140, 'Spectral Penitentiary', 0, 24456, 'SpecPen CellBranch Tutorial Object', 11000, 11000, 9, 55, 0, NULL, NULL),
              (12, 130, 'Spectral Penitentiary', 0, 24061, 'Administration Turret', 15080, 15080, 9, 55, 1, NULL, NULL),
              (150, 155, 'Spectral Penitentiary', 0, 23508, 'Murcian Overseer', 5000000, 5000000, 9, 55, 1, NULL, NULL);
            "#,
            )
            .unwrap();
        let tutorial_id: i64 = db
            .conn
            .query_row(
                "SELECT id FROM fights WHERE boss_object_type = 24456 LIMIT 1",
                [],
                |r| r.get(0),
            )
            .unwrap();
        db.conn
            .execute(
                "INSERT INTO fight_participants
                 (fight_id, object_id, object_type, name, equip0, equip1, equip2, equip3,
                  damage, hits, is_local, provenance)
                 VALUES (?1, 1, 0, 'Lovens', 0, 0, 0, 0, 100, 5, 1, 'self-computed')",
                params![tutorial_id],
            )
            .unwrap();

        // Re-run migrations from v37.
        db.conn.execute_batch("PRAGMA user_version = 37").unwrap();
        db.initialize(None).unwrap();
        finish_recurring_repairs(&mut db, None);
        let version: i32 = db
            .conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(version, SCHEMA_VERSION);

        // Every tutorial-object and turret row and its participants are purged.
        let tutorial: i64 = db
            .conn
            .query_row(
                "SELECT COUNT(*) FROM fights WHERE boss_object_type IN (24061, 24454, 24455, 24456, 24457, 24458, 24459)",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(tutorial, 0, "SpecPen tutorial and turret fights purged");
        let orphan_parts: i64 = db
            .conn
            .query_row(
                "SELECT COUNT(*) FROM fight_participants WHERE fight_id = ?1",
                params![tutorial_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(orphan_parts, 0, "purged tutorial participants removed");
        // The real boss card survives untouched.
        let boss: i64 = db
            .conn
            .query_row(
                "SELECT COUNT(*) FROM fights WHERE boss_object_type = 23508",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(boss, 1, "Murcian Overseer fight preserved");
    }

    #[test]
    fn v38_to_v39_adds_aux_member_count_column() {
        let mut db = CombatDatabase {
            conn: Connection::open_in_memory().unwrap(),
            loot_reader: None,
            boss_mark_ids_json: None,
        };
        // A pre-v39 fights table lacks the aux_member_count column.
        db.conn
            .execute_batch(
                r#"
            CREATE TABLE fights (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                started_at INTEGER NOT NULL, ended_at INTEGER NOT NULL,
                dungeon TEXT NOT NULL, map_seed INTEGER NOT NULL,
                boss_object_type INTEGER NOT NULL, boss_name TEXT NOT NULL,
                boss_max_hp INTEGER NOT NULL, boss_start_hp INTEGER NOT NULL,
                local_object_id INTEGER NOT NULL, local_char_id INTEGER NOT NULL DEFAULT 0,
                killed INTEGER NOT NULL, encounter_id TEXT, encounter_run_id TEXT,
                boss_group TEXT, local_close_calls INTEGER NOT NULL DEFAULT 0
            );
            CREATE TABLE encounter_runs (
                run_id TEXT PRIMARY KEY, encounter_id TEXT, dungeon TEXT,
                started_at INTEGER, ended_at INTEGER, killed INTEGER
            );
            CREATE TABLE fight_participants (fight_id INTEGER, object_id INTEGER);
            CREATE TABLE stat_awards(card_key TEXT PRIMARY KEY, char_id INTEGER, lone INTEGER, last INTEGER, most INTEGER);
            PRAGMA user_version = 38;
            "#,
            )
            .unwrap();
        assert!(!db.column_exists("fights", "aux_member_count").unwrap());

        db.initialize(None).unwrap();
        finish_recurring_repairs(&mut db, None);

        let version: i32 = db
            .conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(version, SCHEMA_VERSION);
        assert!(
            db.column_exists("fights", "aux_member_count").unwrap(),
            "aux_member_count column added by migration"
        );
    }

    #[test]
    fn v58_to_v59_relabels_reskinned_janus_and_stone_guardians() {
        let mut db = CombatDatabase {
            conn: Connection::open_in_memory().unwrap(),
            loot_reader: None,
            boss_mark_ids_json: None,
        };
        db.initialize(None).unwrap();
        finish_recurring_repairs(&mut db, None);
        // A database written before the canonical-dungeon table covered the
        // Season 31 reskins stored their realm-spawned Oryx's Castle bosses under
        // the raw realm map name.
        db.conn
            .execute_batch(
                r#"
            INSERT INTO fights
              (started_at, ended_at, dungeon, map_seed, boss_object_type, boss_name,
               boss_max_hp, boss_start_hp, local_object_id, local_char_id, killed,
               encounter_run_id, boss_group)
              VALUES
              (12, 130, 'Realm', 7, 46385, 'Janus the Doorwarden', 60000, 60000, 9, 55, 1, NULL, NULL),
              (150, 155, 'Realm', 7, 46390, 'Stone Guardian', 60000, 60000, 9, 55, 1, NULL, NULL),
              (200, 210, 'Realm', 7, 4000, 'Some Realm Boss', 90000, 90000, 9, 55, 1, NULL, NULL);
            "#,
            )
            .unwrap();

        // Re-run migrations from v58.
        db.conn.execute_batch("PRAGMA user_version = 58").unwrap();
        db.initialize(None).unwrap();
        finish_recurring_repairs(&mut db, None);
        let version: i32 = db
            .conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(version, SCHEMA_VERSION);

        let relocated: i64 = db
            .conn
            .query_row(
                "SELECT COUNT(*) FROM fights
                 WHERE dungeon = 'Oryx''s Castle' AND boss_object_type IN (46385, 46390)",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(relocated, 2, "reskinned realm bosses relabelled");
        // A genuine realm boss keeps its Realm label.
        let realm: i64 = db
            .conn
            .query_row(
                "SELECT COUNT(*) FROM fights WHERE dungeon = 'Realm' AND boss_object_type = 4000",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(realm, 1, "unrelated realm boss untouched");
    }

    #[test]
    fn backfill_groups_legacy_oryxs_castle_bosses() {
        let mut db = CombatDatabase {
            conn: Connection::open_in_memory().unwrap(),
            loot_reader: None,
            boss_mark_ids_json: None,
        };
        db.initialize(None).unwrap();
        // Legacy realm-locked rows (no synthetic run) for the same instance: the
        // Stone Guardians and Janus must fold into one Oryx's Castle card on open,
        // like a live run, rather than three separate "Realm" cards.
        db.conn
            .execute_batch(
                r#"
            INSERT INTO fights
              (started_at, ended_at, dungeon, map_seed, boss_object_type, boss_name,
               boss_max_hp, boss_start_hp, local_object_id, local_char_id, killed,
               encounter_run_id, boss_group)
              VALUES
              (1000, 2000, 'Oryx''s Castle', 7, 46390, 'Stone Guardian', 60000, 60000, 9, 55, 1, NULL, NULL),
              (1100, 2100, 'Oryx''s Castle', 7, 46391, 'Stone Guardian', 60000, 60000, 9, 55, 1, NULL, NULL),
              (1200, 3000, 'Oryx''s Castle', 7, 46385, 'Janus the Doorwarden', 60000, 60000, 9, 55, 1, NULL, NULL);
            "#,
            )
            .unwrap();

        db.backfill_encounter_runs().unwrap();

        let runs: i64 = db
            .conn
            .query_row(
                "SELECT COUNT(DISTINCT encounter_run_id) FROM fights
                 WHERE dungeon = 'Oryx''s Castle' AND encounter_run_id IS NOT NULL",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(runs, 1, "same-instance bosses group into one run");

        // A different instance (seed) stays separate.
        db.conn
            .execute_batch(
                r#"
            INSERT INTO fights
              (started_at, ended_at, dungeon, map_seed, boss_object_type, boss_name,
               boss_max_hp, boss_start_hp, local_object_id, local_char_id, killed,
               encounter_run_id, boss_group)
              VALUES
              (1000, 2000, 'Oryx''s Castle', 8, 46385, 'Janus the Doorwarden', 60000, 60000, 9, 55, 1, NULL, NULL);
            "#,
            )
            .unwrap();
        db.backfill_encounter_runs().unwrap();
        let runs: i64 = db
            .conn
            .query_row(
                "SELECT COUNT(DISTINCT encounter_run_id) FROM fights
                 WHERE dungeon = 'Oryx''s Castle' AND encounter_run_id IS NOT NULL",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(runs, 2, "a different instance is its own run");
    }

    #[test]
    fn v59_to_v60_relabels_reskinned_oryx() {
        let mut db = CombatDatabase {
            conn: Connection::open_in_memory().unwrap(),
            loot_reader: None,
            boss_mark_ids_json: None,
        };
        db.initialize(None).unwrap();
        finish_recurring_repairs(&mut db, None);
        db.conn
            .execute_batch(
                r#"
            INSERT INTO fights
              (started_at, ended_at, dungeon, map_seed, boss_object_type, boss_name,
               boss_max_hp, boss_start_hp, local_object_id, local_char_id, killed,
               encounter_run_id, boss_group)
              VALUES
              (12, 130, 'Realm', 7, 45973, 'Oryx the Mad God', 60000, 60000, 9, 55, 1, NULL, NULL),
              (150, 155, 'Realm', 8, 28989, 'Oryx the Mad God', 60000, 60000, 9, 55, 1, NULL, NULL);
            "#,
            )
            .unwrap();

        db.conn.execute_batch("PRAGMA user_version = 59").unwrap();
        db.initialize(None).unwrap();
        finish_recurring_repairs(&mut db, None);

        let chamber: i64 = db
            .conn
            .query_row(
                "SELECT COUNT(*) FROM fights WHERE boss_object_type = 45973 AND dungeon = 'Oryx''s Chamber'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(chamber, 1, "infested Oryx 1 relabelled to Oryx's Chamber");
        let cellar: i64 = db
            .conn
            .query_row(
                "SELECT COUNT(*) FROM fights WHERE boss_object_type = 28989 AND dungeon = 'Wine Cellar'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(cellar, 1, "infested Oryx 2 relabelled to Wine Cellar");
    }

    #[test]
    fn v39_to_v40_purges_turret_left_behind_by_v38() {
        let mut db = CombatDatabase {
            conn: Connection::open_in_memory().unwrap(),
            loot_reader: None,
            boss_mark_ids_json: None,
        };
        db.initialize(None).unwrap();
        finish_recurring_repairs(&mut db, None);
        // A database that reached v39 during earlier testing still holds an
        // Administration Turret (24061) row because the v38 purge gained that type
        // only after this database had already advanced past v38.
        db.conn
            .execute_batch(
                r#"
            INSERT INTO fights
              (started_at, ended_at, dungeon, map_seed, boss_object_type, boss_name,
               boss_max_hp, boss_start_hp, local_object_id, local_char_id, killed,
               encounter_run_id, boss_group)
              VALUES
              (12, 130, 'Spectral Penitentiary', 0, 24061, 'Administration Turret', 15080, 15080, 9, 55, 1, NULL, NULL),
              (150, 155, 'Spectral Penitentiary', 0, 23508, 'Murcian Overseer', 5000000, 5000000, 9, 55, 1, NULL, NULL);
            "#,
            )
            .unwrap();

        // Re-run migrations from v39.
        db.conn.execute_batch("PRAGMA user_version = 39").unwrap();
        db.initialize(None).unwrap();
        finish_recurring_repairs(&mut db, None);
        let version: i32 = db
            .conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(version, SCHEMA_VERSION);

        let turret: i64 = db
            .conn
            .query_row(
                "SELECT COUNT(*) FROM fights WHERE boss_object_type = 24061",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(turret, 0, "Administration Turret purged by v40");
        let boss: i64 = db
            .conn
            .query_row(
                "SELECT COUNT(*) FROM fights WHERE boss_object_type = 23508",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(boss, 1, "Murcian Overseer fight preserved");
    }

    #[test]
    fn v40_to_v41_purges_specpen_switches_and_gravestones() {
        let mut db = CombatDatabase {
            conn: Connection::open_in_memory().unwrap(),
            loot_reader: None,
            boss_mark_ids_json: None,
        };
        db.initialize(None).unwrap();
        finish_recurring_repairs(&mut db, None);
        // A Spectral Penitentiary run recorded before the fix: a branch Door
        // Switch (23840), a colored Torture floor switch (44357) and a Gretch
        // gravestone (23708) all logged as spurious cards via the HP fallback,
        // plus the real Griefkeeper Zole boss (23659, killed). A Sentipede body
        // segment (23934) is also present and must NOT be purged.
        db.conn
            .execute_batch(
                r#"
            INSERT INTO fights
              (started_at, ended_at, dungeon, map_seed, boss_object_type, boss_name,
               boss_max_hp, boss_start_hp, local_object_id, local_char_id, killed,
               encounter_run_id, boss_group)
              VALUES
              (10, 30, 'Spectral Penitentiary', 0, 23840, 'Doctor Lobotomik', 10000, 10000, 9, 55, 0, NULL, NULL),
              (12, 32, 'Spectral Penitentiary', 0, 44357, 'Doctor Lobotomik', 10000, 10000, 9, 55, 0, NULL, NULL),
              (14, 34, 'Spectral Penitentiary', 0, 23708, 'Griefkeeper Zole', 10000, 10000, 9, 55, 0, NULL, NULL),
              (40, 60, 'Spectral Penitentiary', 0, 23934, 'Doctor Lobotomik', 43875, 43875, 9, 55, 0, NULL, NULL),
              (150, 155, 'Spectral Penitentiary', 0, 23659, 'Griefkeeper Zole', 1721250, 1721250, 9, 55, 1, NULL, NULL);
            "#,
            )
            .unwrap();
        let switch_id: i64 = db
            .conn
            .query_row(
                "SELECT id FROM fights WHERE boss_object_type = 23840 LIMIT 1",
                [],
                |r| r.get(0),
            )
            .unwrap();
        db.conn
            .execute(
                "INSERT INTO fight_participants
                 (fight_id, object_id, object_type, name, equip0, equip1, equip2, equip3,
                  damage, hits, is_local, provenance)
                 VALUES (?1, 1, 0, 'Lovens', 0, 0, 0, 0, 100, 5, 1, 'self-computed')",
                params![switch_id],
            )
            .unwrap();

        // Re-run migrations from v40.
        db.conn.execute_batch("PRAGMA user_version = 40").unwrap();
        db.initialize(None).unwrap();
        finish_recurring_repairs(&mut db, None);
        let version: i32 = db
            .conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(version, SCHEMA_VERSION);

        let props: i64 = db
            .conn
            .query_row(
                "SELECT COUNT(*) FROM fights WHERE boss_object_type IN
                 (23708, 23747, 23840, 23932, 24412, 44354, 44355, 44356, 44357, 44358, 44359, 44360, 44361)",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(props, 0, "SpecPen switch and gravestone fights purged");
        let orphan_parts: i64 = db
            .conn
            .query_row(
                "SELECT COUNT(*) FROM fight_participants WHERE fight_id = ?1",
                params![switch_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(orphan_parts, 0, "purged switch participants removed");
        // The real boss and the Sentipede segment survive (the segment folds at
        // display time, so its damage must be preserved).
        let boss: i64 = db
            .conn
            .query_row(
                "SELECT COUNT(*) FROM fights WHERE boss_object_type = 23659",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(boss, 1, "Griefkeeper Zole fight preserved");
        let segment: i64 = db
            .conn
            .query_row(
                "SELECT COUNT(*) FROM fights WHERE boss_object_type = 23934",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            segment, 1,
            "Sentipede body segment preserved for display-time fold"
        );
    }

    #[test]
    fn v30_to_v31_purges_city_rat_minions() {
        let mut db = CombatDatabase {
            conn: Connection::open_in_memory().unwrap(),
            loot_reader: None,
            boss_mark_ids_json: None,
        };
        db.initialize(None).unwrap();
        finish_recurring_repairs(&mut db, None);
        // A Rat Extermination visit recorded before the fix: the real Mammoth
        // City Rat (18007) plus event-scaled minion rats (18000, 18047) that were
        // logged as their own spam cards.
        db.conn
            .execute_batch(
                r#"
            INSERT INTO fights
              (started_at, ended_at, dungeon, map_seed, boss_object_type, boss_name,
               boss_max_hp, boss_start_hp, local_object_id, local_char_id, killed,
               encounter_run_id, boss_group)
              VALUES
              (10, 20, 'Realm', 0, 18000, 'Giant City Rat', 12000, 12000, 9, 55, 1, NULL, NULL),
              (25, 30, 'Realm', 0, 18047, 'Special Small City Rat', 10000, 10000, 9, 55, 1, NULL, NULL),
              (40, 90, 'Realm', 0, 18007, 'Mammoth City Rat', 75000, 75000, 9, 55, 1, NULL, NULL);
            "#,
            )
            .unwrap();
        let minion_id: i64 = db
            .conn
            .query_row(
                "SELECT id FROM fights WHERE boss_object_type = 18000 LIMIT 1",
                [],
                |r| r.get(0),
            )
            .unwrap();
        db.conn
            .execute(
                "INSERT INTO fight_participants
                 (fight_id, object_id, object_type, name, equip0, equip1, equip2, equip3,
                  damage, hits, is_local, provenance)
                 VALUES (?1, 1, 0, 'Lovens', 0, 0, 0, 0, 100, 5, 1, 'self-computed')",
                params![minion_id],
            )
            .unwrap();

        // Re-run migrations from v30.
        db.conn.execute_batch("PRAGMA user_version = 30").unwrap();
        db.initialize(None).unwrap();
        finish_recurring_repairs(&mut db, None);
        let version: i32 = db
            .conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(version, SCHEMA_VERSION);

        // Every minion rat row and its participants are purged.
        let minions: i64 = db
            .conn
            .query_row(
                "SELECT COUNT(*) FROM fights WHERE boss_object_type IN (18000, 18003, 18047, 18049)",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(minions, 0, "City Rat minion fights purged");
        let orphan_parts: i64 = db
            .conn
            .query_row(
                "SELECT COUNT(*) FROM fight_participants WHERE fight_id = ?1",
                params![minion_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(orphan_parts, 0, "purged minion participants removed");
        // The Mammoth City Rat card survives untouched.
        let mammoth: i64 = db
            .conn
            .query_row(
                "SELECT COUNT(*) FROM fights WHERE boss_object_type = 18007",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(mammoth, 1, "Mammoth City Rat fight preserved");
    }

    #[test]
    fn v31_to_v32_renames_marble_colossus_survival_segments() {
        let mut db = CombatDatabase {
            conn: Connection::open_in_memory().unwrap(),
            loot_reader: None,
            boss_mark_ids_json: None,
        };
        db.initialize(None).unwrap();
        finish_recurring_repairs(&mut db, None);
        // A Lost Halls run recorded before the fix, with the old segment names.
        db.conn
            .execute_batch(
                r#"
            INSERT INTO fights
              (started_at, ended_at, dungeon, map_seed, boss_object_type, boss_name,
               boss_max_hp, boss_start_hp, local_object_id, local_char_id, killed,
               encounter_run_id, boss_group)
              VALUES
              (10, 20, 'Lost Halls', 0, 45073, 'Marble Colossus (First Coming)', 100, 100, 9, 55, 1, NULL, NULL),
              (25, 40, 'Lost Halls', 0, 45073, 'Marble Colossus (Second Coming)', 100, 100, 9, 55, 1, NULL, NULL);
            "#,
            )
            .unwrap();

        // Re-run migrations from v31.
        db.conn.execute_batch("PRAGMA user_version = 31").unwrap();
        db.initialize(None).unwrap();
        finish_recurring_repairs(&mut db, None);
        let version: i32 = db
            .conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(version, SCHEMA_VERSION);

        let names: Vec<String> = {
            let mut stmt = db
                .conn
                .prepare("SELECT boss_name FROM fights WHERE boss_object_type = 45073 ORDER BY started_at")
                .unwrap();
            let rows = stmt.query_map([], |r| r.get::<_, String>(0)).unwrap();
            rows.map(|r| r.unwrap()).collect()
        };
        assert_eq!(
            names,
            vec![
                "Marble Colossus (Pre-survival)".to_string(),
                "Marble Colossus (Post-survival)".to_string(),
            ],
            "old survival-phase labels renamed"
        );
    }

    #[test]
    fn v45_to_v46_relabels_collapsed_marble_colossus_full_kills() {
        let mut db = CombatDatabase {
            conn: Connection::open_in_memory().unwrap(),
            loot_reader: None,
            boss_mark_ids_json: None,
        };
        db.initialize(None).unwrap();
        finish_recurring_repairs(&mut db, None);
        // Legacy MBC cards recorded before the taunt-driven split:
        //  - run A: a collapsed full-kill whose split never fired, local player
        //    SURVIVED (end_status 'present'), no Post-survival sibling -> relabel.
        //  - run B: a genuine pre-survival segment that DOES have a Post-survival
        //    sibling -> keep both labels.
        //  - run C: an abandoned pre-survival phase (killed = 0) -> keep label.
        //  - run D: collapsed and killed = 1, but the local player DIED in the
        //    fight -> abandoned, not a full kill -> keep the (Pre-survival) label.
        db.conn
            .execute_batch(
                r#"
            INSERT INTO fights
              (id, started_at, ended_at, dungeon, map_seed, boss_object_type, boss_name,
               boss_max_hp, boss_start_hp, local_object_id, local_char_id, killed,
               encounter_run_id, boss_group)
              VALUES
              (1, 10, 20, 'Lost Halls', 0, 45073, 'Marble Colossus (Pre-survival)', 100, 100, 9, 55, 1, 'A', NULL),
              (2, 30, 40, 'Lost Halls', 0, 45073, 'Marble Colossus (Pre-survival)', 100, 100, 9, 55, 1, 'B', NULL),
              (3, 45, 55, 'Lost Halls', 0, 45073, 'Marble Colossus (Post-survival)', 100, 100, 9, 55, 1, 'B', NULL),
              (4, 60, 70, 'Lost Halls', 0, 45073, 'Marble Colossus (Pre-survival)', 100, 100, 9, 55, 0, 'C', NULL),
              (5, 80, 90, 'Lost Halls', 0, 45073, 'Marble Colossus (Pre-survival)', 100, 100, 9, 55, 1, 'D', NULL);
            INSERT INTO fight_participants
              (fight_id, object_id, object_type, name, equip0, equip1, equip2, equip3,
               damage, hits, is_local, provenance, end_status)
              VALUES
              (1, 9, 0x0300, 'Me', -1, -1, -1, -1, 100, 5, 1, 'observed', 'present'),
              (2, 9, 0x0300, 'Me', -1, -1, -1, -1, 100, 5, 1, 'observed', 'present'),
              (3, 9, 0x0300, 'Me', -1, -1, -1, -1, 100, 5, 1, 'observed', 'present'),
              (4, 9, 0x0300, 'Me', -1, -1, -1, -1, 100, 5, 1, 'observed', 'present'),
              (5, 9, 0x0300, 'Me', -1, -1, -1, -1, 100, 5, 1, 'observed', 'died');
            "#,
            )
            .unwrap();

        db.conn.execute_batch("PRAGMA user_version = 45").unwrap();
        db.initialize(None).unwrap();
        finish_recurring_repairs(&mut db, None);
        let version: i32 = db
            .conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(version, SCHEMA_VERSION);

        let names: Vec<(String, String)> = {
            let mut stmt = db
                .conn
                .prepare(
                    "SELECT encounter_run_id, boss_name FROM fights \
                     WHERE boss_object_type = 45073 ORDER BY started_at",
                )
                .unwrap();
            let rows = stmt
                .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
                .unwrap();
            rows.map(|r| r.unwrap()).collect()
        };
        assert_eq!(
            names,
            vec![
                ("A".to_string(), "Marble Colossus".to_string()),
                (
                    "B".to_string(),
                    "Marble Colossus (Pre-survival)".to_string()
                ),
                (
                    "B".to_string(),
                    "Marble Colossus (Post-survival)".to_string()
                ),
                (
                    "C".to_string(),
                    "Marble Colossus (Pre-survival)".to_string()
                ),
                (
                    "D".to_string(),
                    "Marble Colossus (Pre-survival)".to_string()
                ),
            ],
            "only the collapsed full-kill the local player survived drops its suffix"
        );
    }

    #[test]
    fn v46_to_v47_purges_legacy_shatters_and_woodland_trash() {
        let mut db = CombatDatabase {
            conn: Connection::open_in_memory().unwrap(),
            loot_reader: None,
            boss_mark_ids_json: None,
        };
        db.initialize(None).unwrap();
        finish_recurring_repairs(&mut db, None);
        // A Legacy The Shatters run: three real bosses (Forgotten Sentinel 52556,
        // Twilight Archmage 52557, the King 52560), a kept aux bird (Blizzard
        // 52564) and trash (Royal Guardian 52558). A Legacy Woodland Labyrinth
        // run: the three Megamoth forms (52662/52663/52665) plus a Mecha Squirrel
        // (52658) that must be purged.
        db.conn
            .execute_batch(
                r#"
            INSERT INTO fights
              (started_at, ended_at, dungeon, map_seed, boss_object_type, boss_name,
               boss_max_hp, boss_start_hp, local_object_id, local_char_id, killed,
               encounter_run_id, boss_group)
              VALUES
              (10, 40, 'Legacy The Shatters', 7, 52556, 'The Forgotten Sentinel', 50000, 50000, 9, 55, 1, 'shtrs', NULL),
              (50, 90, 'Legacy The Shatters', 7, 52557, 'Twilight Archmage', 113460, 113460, 9, 55, 1, 'shtrs', NULL),
              (55, 85, 'Legacy The Shatters', 7, 52564, 'Blizzard', 15000, 15000, 9, 55, 1, 'shtrs', NULL),
              (60, 80, 'Legacy The Shatters', 7, 52558, 'Royal Guardian', 14640, 14640, 9, 55, 0, 'shtrs', NULL),
              (95, 100, 'Legacy The Shatters', 7, 52560, 'The Forgotten King', 146400, 146400, 9, 55, 1, 'shtrs', NULL),
              (200, 230, 'Legacy Woodland Labyrinth', 3, 52662, 'Retro Megamoth Larva', 124920, 124920, 9, 55, 0, 'wlab', NULL),
              (210, 240, 'Legacy Woodland Labyrinth', 3, 52663, 'Retro Mammoth Megamoth', 124920, 124920, 9, 55, 0, 'wlab', NULL),
              (205, 235, 'Legacy Woodland Labyrinth', 3, 52658, 'Mecha Squirrel', 10000, 10000, 9, 55, 0, 'wlab', NULL),
              (245, 250, 'Legacy Woodland Labyrinth', 3, 52665, 'Retro Murderous Megamoth', 83280, 83280, 9, 55, 1, 'wlab', NULL);
            "#,
            )
            .unwrap();
        db.conn
            .execute_batch(
                r#"
            INSERT INTO encounter_runs (run_id, encounter_id, dungeon, started_at, ended_at, killed)
              VALUES ('shtrs', 'dungeon_run', 'Legacy The Shatters', 10, 100, 1),
                     ('wlab', 'dungeon_run', 'Legacy Woodland Labyrinth', 200, 250, 1);
            "#,
            )
            .unwrap();

        // Re-run migrations from v46.
        db.conn.execute_batch("PRAGMA user_version = 46").unwrap();
        db.initialize(None).unwrap();
        finish_recurring_repairs(&mut db, None);
        let version: i32 = db
            .conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(version, SCHEMA_VERSION);

        // Trash purged: Royal Guardian, Mecha Squirrel (the King 52560 survives).
        let trash: i64 = db
            .conn
            .query_row(
                "SELECT COUNT(*) FROM fights WHERE boss_object_type IN (52558, 52658)",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(trash, 0, "legacy Shatters/Woodland trash purged");

        // Real bosses (incl. the King 52560) and the kept Blizzard aux row survive.
        let kept: i64 = db
            .conn
            .query_row(
                "SELECT COUNT(*) FROM fights WHERE boss_object_type IN
                 (52556, 52557, 52560, 52564, 52662, 52663, 52665)",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(kept, 7, "real bosses + kept Blizzard aux preserved");

        // Run span keeps the King's ended_at=100 (the King is no longer purged).
        let shtrs_span: (i64, i64) = db
            .conn
            .query_row(
                "SELECT started_at, ended_at FROM encounter_runs WHERE run_id = 'shtrs'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(shtrs_span, (10, 100));
    }

    #[test]
    fn v54_to_v55_adds_the_petless_flag() {
        let mut db = CombatDatabase {
            conn: Connection::open_in_memory().unwrap(),
            loot_reader: None,
            boss_mark_ids_json: None,
        };
        db.initialize(None).unwrap();
        finish_recurring_repairs(&mut db, None);
        // A Moonlight Village fight recorded before Challenge Mode was tracked:
        // the row predates the column, so it has to default to "not petless".
        db.conn
            .execute_batch(
                r#"
            INSERT INTO fights
              (started_at, ended_at, dungeon, map_seed, boss_object_type, boss_name,
               boss_max_hp, boss_start_hp, local_object_id, local_char_id, killed,
               encounter_run_id, boss_group, leisurely, shatters_hm)
              VALUES
              (10, 40, 'Moonlight Village', 7, 20450, 'Kitsune Umi', 360000, 360000, 9, 55, 1, NULL, NULL, 1, 0);
            "#,
            )
            .unwrap();

        db.conn.execute_batch("PRAGMA user_version = 54").unwrap();
        db.initialize(None).unwrap();
        finish_recurring_repairs(&mut db, None);
        let version: i32 = db
            .conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(version, SCHEMA_VERSION);

        let legacy = db.fight_detail(1).unwrap().expect("legacy row survives");
        assert!(!legacy.petless, "legacy rows are not petless");
        assert!(legacy.leisurely, "the rest of the row is untouched");

        // The flag round-trips through a fresh insert.
        let mut fight = sample_fight();
        fight.dungeon = "Moonlight Village".to_string();
        fight.petless = true;
        let id = db.insert_fight(&fight).unwrap();
        let read_back = db.fight_detail(id).unwrap().expect("inserted fight");
        assert!(read_back.petless, "the petless flag persists");
    }

    #[test]
    fn v55_to_v56_adds_the_spectral_hm_flag() {
        let mut db = CombatDatabase {
            conn: Connection::open_in_memory().unwrap(),
            loot_reader: None,
            boss_mark_ids_json: None,
        };
        db.initialize(None).unwrap();
        finish_recurring_repairs(&mut db, None);
        // A Spectral Penitentiary run recorded before hard mode was tracked: the
        // row predates the column, so it has to default to "not hard mode".
        db.conn
            .execute_batch(
                r#"
            INSERT INTO fights
              (started_at, ended_at, dungeon, map_seed, boss_object_type, boss_name,
               boss_max_hp, boss_start_hp, local_object_id, local_char_id, killed,
               encounter_run_id, boss_group, leisurely, petless, shatters_hm)
              VALUES
              (10, 40, 'Spectral Penitentiary', 7, 23681, 'Soulwarden Murcian', 400000, 400000, 9, 55, 1, NULL, NULL, 0, 0, 0);
            "#,
            )
            .unwrap();

        db.conn.execute_batch("PRAGMA user_version = 55").unwrap();
        db.initialize(None).unwrap();
        finish_recurring_repairs(&mut db, None);
        let version: i32 = db
            .conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(version, SCHEMA_VERSION);

        let legacy = db.fight_detail(1).unwrap().expect("legacy row survives");
        assert!(!legacy.spectral_hm, "legacy rows are not hard mode");

        // The flag round-trips through a fresh insert.
        let mut fight = sample_fight();
        fight.dungeon = "Spectral Penitentiary".to_string();
        fight.spectral_hm = true;
        let id = db.insert_fight(&fight).unwrap();
        let read_back = db.fight_detail(id).unwrap().expect("inserted fight");
        assert!(read_back.spectral_hm, "the hard-mode flag persists");
    }

    #[test]
    fn spectral_hard_mode_is_recorded_at_run_level() {
        // A run where both mini-bosses taunted and Murcian was therefore hard
        // mode, plus a second regular run: only the first is hard mode as read
        // back for the fight card.
        let mut db = CombatDatabase::open_in_memory().unwrap();
        let mut hm_mini = sample_fight();
        hm_mini.dungeon = "Spectral Penitentiary".to_string();
        hm_mini.map_seed = 7;
        hm_mini.boss_object_type = 23659; // Griefkeeper Zole
        hm_mini.boss_name = "Griefkeeper Zole".to_string();
        hm_mini.spectral_hm = true;
        let mut hm_final = hm_mini.clone();
        hm_final.boss_object_type = 23681; // Soulwarden Murcian
        hm_final.boss_name = "Soulwarden Murcian".to_string();
        let mut regular = hm_mini.clone();
        regular.map_seed = 8;
        regular.boss_object_type = 23681;
        regular.boss_name = "Soulwarden Murcian".to_string();
        regular.spectral_hm = false;
        for fight in [&hm_mini, &hm_final, &regular] {
            db.insert_fight(fight).unwrap();
        }

        let summaries = db.recent_fights(10).unwrap();
        let murcian = |seed: i32| {
            summaries
                .iter()
                .find(|f| f.map_seed == seed && f.boss_name == "Soulwarden Murcian")
                .expect("murcian row")
        };
        assert!(murcian(7).spectral_hm, "the hard-mode run reads back as HM");
        assert!(!murcian(8).spectral_hm, "the regular run is untouched");
        // The mini-boss row of the hard-mode run carries the mode too, so the
        // card can tag it before Murcian is reached.
        assert!(summaries
            .iter()
            .any(|f| f.boss_name == "Griefkeeper Zole" && f.spectral_hm));
    }

    #[test]
    fn v53_to_v54_renames_the_shattered_queen() {
        let mut db = CombatDatabase {
            conn: Connection::open_in_memory().unwrap(),
            loot_reader: None,
            boss_mark_ids_json: None,
        };
        db.initialize(None).unwrap();
        finish_recurring_repairs(&mut db, None);
        // A hard-mode Shatters run recorded while the queen's object still fell
        // back to its internal catalog name.
        db.conn
            .execute_batch(
                r#"
            INSERT INTO fights
              (started_at, ended_at, dungeon, map_seed, boss_object_type, boss_name,
               boss_max_hp, boss_start_hp, local_object_id, local_char_id, killed,
               encounter_run_id, boss_group, shatters_hm)
              VALUES
              (10, 40, 'The Shatters', 7, 17494, 'Shatters A22', 100000, 100000, 9, 55, 1, NULL, NULL, 1),
              (20, 35, 'The Shatters', 7, 29039, 'King Azamoth', 300000, 300000, 9, 55, 1, NULL, NULL, 1);
            "#,
            )
            .unwrap();

        db.conn.execute_batch("PRAGMA user_version = 53").unwrap();
        db.initialize(None).unwrap();
        finish_recurring_repairs(&mut db, None);
        let version: i32 = db
            .conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(version, SCHEMA_VERSION);

        let queen: String = db
            .conn
            .query_row(
                "SELECT boss_name FROM fights WHERE boss_object_type = 17494",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(queen, "The Shattered Queen");
        // Every other row keeps the name it was recorded with.
        let king: String = db
            .conn
            .query_row(
                "SELECT boss_name FROM fights WHERE boss_object_type = 29039",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(king, "King Azamoth");
    }

    #[test]
    fn v49_to_v50_purges_galleon_admiral() {
        let mut db = CombatDatabase {
            conn: Connection::open_in_memory().unwrap(),
            loot_reader: None,
            boss_mark_ids_json: None,
        };
        db.initialize(None).unwrap();
        finish_recurring_repairs(&mut db, None);
        // A Bilgewater's Galleon run: the tracked boss (20475) plus a Galleon
        // Admiral add (34465) that must be purged.
        db.conn
            .execute_batch(
                r#"
            INSERT INTO fights
              (started_at, ended_at, dungeon, map_seed, boss_object_type, boss_name,
               boss_max_hp, boss_start_hp, local_object_id, local_char_id, killed,
               encounter_run_id, boss_group)
              VALUES
              (10, 40, 'Bilgewater''s Galleon', 7, 20475, 'Bilgewater''s Galleon', 70000, 70000, 9, 55, 1, NULL, NULL),
              (20, 35, 'Bilgewater''s Galleon', 7, 34465, 'Galleon Admiral', 30000, 30000, 9, 55, 0, NULL, NULL);
            "#,
            )
            .unwrap();

        db.conn.execute_batch("PRAGMA user_version = 49").unwrap();
        db.initialize(None).unwrap();
        finish_recurring_repairs(&mut db, None);
        let version: i32 = db
            .conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(version, SCHEMA_VERSION);

        let admiral: i64 = db
            .conn
            .query_row(
                "SELECT COUNT(*) FROM fights WHERE boss_object_type = 34465",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(admiral, 0, "Galleon Admiral add purged");
        let boss: i64 = db
            .conn
            .query_row(
                "SELECT COUNT(*) FROM fights WHERE boss_object_type = 20475",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(boss, 1, "Bilgewater's Galleon boss preserved");
    }

    #[test]
    fn v8_to_v9_adds_skin_and_dye_columns() {
        let conn = Connection::open_in_memory().unwrap();
        // A v8 schema: fight_participants lacks skin_id/tex1/tex2.
        conn.execute_batch(
            r#"
            CREATE TABLE fights (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                started_at INTEGER NOT NULL, ended_at INTEGER NOT NULL,
                dungeon TEXT NOT NULL, map_seed INTEGER NOT NULL,
                boss_object_type INTEGER NOT NULL, boss_name TEXT NOT NULL,
                boss_max_hp INTEGER NOT NULL, boss_start_hp INTEGER NOT NULL,
                local_object_id INTEGER NOT NULL,
                local_char_id INTEGER NOT NULL DEFAULT 0, killed INTEGER NOT NULL,
                encounter_id TEXT, encounter_run_id TEXT, boss_group TEXT
            );
            CREATE TABLE encounter_runs (
                run_id TEXT PRIMARY KEY, encounter_id TEXT NOT NULL, dungeon TEXT NOT NULL,
                started_at INTEGER NOT NULL, ended_at INTEGER NOT NULL, killed INTEGER NOT NULL DEFAULT 0
            );
            CREATE TABLE fight_participants (
                id INTEGER PRIMARY KEY AUTOINCREMENT, fight_id INTEGER NOT NULL,
                object_id INTEGER NOT NULL, object_type INTEGER NOT NULL, name TEXT NOT NULL,
                equip0 INTEGER NOT NULL, equip1 INTEGER NOT NULL,
                equip2 INTEGER NOT NULL, equip3 INTEGER NOT NULL, enchants TEXT,
                damage INTEGER NOT NULL, hits INTEGER NOT NULL,
                is_local INTEGER NOT NULL, provenance TEXT NOT NULL
            );
            INSERT INTO fights
              (started_at, ended_at, dungeon, map_seed, boss_object_type, boss_name,
               boss_max_hp, boss_start_hp, local_object_id, local_char_id, killed)
              VALUES (1, 2, 'Mad Lab', 7, 100, 'Dr Terrible', 500, 500, 9, 55, 1);
            INSERT INTO fight_participants
              (fight_id, object_id, object_type, name, equip0, equip1, equip2, equip3,
               enchants, damage, hits, is_local, provenance)
              VALUES (1, 600, 801, 'Alice', -1, -1, -1, -1, NULL, 100, 5, 0, 'Observed');
            PRAGMA user_version = 8;
            "#,
        )
        .unwrap();

        let mut db = CombatDatabase {
            conn,
            loot_reader: None,
            boss_mark_ids_json: None,
        };
        db.initialize(None).unwrap();
        finish_recurring_repairs(&mut db, None);
        let version: i32 = db
            .conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(version, SCHEMA_VERSION);

        // The new columns exist and old rows default to 0 (class sprite, no dye).
        assert!(db.column_exists("fight_participants", "skin_id").unwrap());
        assert!(db.column_exists("fight_participants", "tex1").unwrap());
        assert!(db.column_exists("fight_participants", "tex2").unwrap());
        let (skin, t1, t2): (i32, i32, i32) = db
            .conn
            .query_row(
                "SELECT skin_id, tex1, tex2 FROM fight_participants LIMIT 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!((skin, t1, t2), (0, 0, 0));

        // New inserts persist skin/dye through the migrated schema.
        db.insert_fight(&sample_fight()).unwrap();
        let f = db.recent_fights(10).unwrap();
        let alice = f
            .iter()
            .flat_map(|r| &r.participants)
            .find(|p| p.name == "Alice")
            .expect("Alice");
        assert_eq!(alice.skin_id, 5678);
        assert_eq!(alice.tex1, 0x0100_00ff);
        assert_eq!(alice.tex2, 0x0100_ff00);
    }

    #[test]
    fn dungeon_time_totals_accumulate_and_read_back() {
        let mut db = CombatDatabase::open_in_memory().unwrap();
        assert!(db.dungeon_time_totals().unwrap().is_empty());

        // Two Shatters runs (one completed), one incomplete Nest run.
        db.add_dungeon_time("The Shatters", 600_000, true).unwrap();
        db.add_dungeon_time("The Shatters", 400_000, true).unwrap();
        db.add_dungeon_time("The Nest", 120_000, false).unwrap();

        let mut totals = db.dungeon_time_totals().unwrap();
        totals.sort_by(|a, b| a.dungeon.cmp(&b.dungeon));
        assert_eq!(totals.len(), 2);

        let nest = totals.iter().find(|t| t.dungeon == "The Nest").unwrap();
        assert_eq!(nest.total_time_ms, 120_000);
        assert_eq!(nest.completions, 0);

        let shatters = totals.iter().find(|t| t.dungeon == "The Shatters").unwrap();
        assert_eq!(shatters.total_time_ms, 1_000_000);
        assert_eq!(shatters.completions, 2);
    }

    #[test]
    fn v42_to_v43_adds_dungeon_time_totals_table() {
        let mut db = CombatDatabase::open_in_memory().unwrap();
        // Simulate a v42 database missing the new counter table.
        db.conn
            .execute_batch("DROP TABLE dungeon_time_totals; PRAGMA user_version = 42;")
            .unwrap();
        db.migrate(42).unwrap();
        let version: i32 = db
            .conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(version, SCHEMA_VERSION);
        db.add_dungeon_time("The Shatters", 5_000, true).unwrap();
        assert_eq!(db.dungeon_time_totals().unwrap().len(), 1);
    }

    #[test]
    fn backfill_seeds_totals_from_legacy_history() {
        let db = CombatDatabase::open_in_memory().unwrap();
        // A grouped Shatters run, a standalone Pirate Cave fight, and a Realm
        // boss that must be excluded from the dungeon counter.
        db.conn
            .execute_batch(
                r#"
                INSERT INTO encounter_runs
                    (run_id, encounter_id, dungeon, started_at, ended_at, killed)
                    VALUES ('r1', 'dungeon_run', 'The Shatters', 1000, 5000, 1);
                INSERT INTO fights
                    (started_at, ended_at, dungeon, map_seed, boss_object_type, boss_name,
                     boss_max_hp, boss_start_hp, local_object_id, local_char_id, killed)
                    VALUES (2000, 3000, 'Pirate Cave', 1, 10, 'Dreadstump', 100, 100, 1, 1, 1);
                INSERT INTO fights
                    (started_at, ended_at, dungeon, map_seed, boss_object_type, boss_name,
                     boss_max_hp, boss_start_hp, local_object_id, local_char_id, killed)
                    VALUES (2000, 8000, 'Realm', 1, 11, 'Ghost King', 100, 100, 1, 1, 1);
                DELETE FROM dungeon_time_totals;
                "#,
            )
            .unwrap();
        db.backfill_dungeon_time_totals().unwrap();

        let totals = db.dungeon_time_totals().unwrap();
        assert_eq!(totals.len(), 2);
        assert!(totals.iter().all(|t| t.dungeon != "Realm"));
        let pc = totals.iter().find(|t| t.dungeon == "Pirate Cave").unwrap();
        assert_eq!(pc.total_time_ms, 1000);
        assert_eq!(pc.completions, 1);
        let sh = totals.iter().find(|t| t.dungeon == "The Shatters").unwrap();
        assert_eq!(sh.total_time_ms, 4000);
        assert_eq!(sh.completions, 1);
    }

    #[test]
    fn batch_delete_and_clear_all() {
        let mut db = CombatDatabase::open_in_memory().unwrap();
        let a = db.insert_fight(&sample_fight()).unwrap();
        let mut second = sample_fight();
        second.boss_name = "Second".to_string();
        let b = db.insert_fight(&second).unwrap();
        assert_eq!(db.fight_count().unwrap(), 2);

        let removed = db
            .delete_selections(&[FightSelection::Single(a), FightSelection::Single(b)])
            .unwrap();
        assert_eq!(removed, 2);
        assert_eq!(db.fight_count().unwrap(), 0);
        // Participant rows were removed alongside the fights.
        let orphans: i64 = db
            .conn
            .query_row("SELECT COUNT(*) FROM fight_participants", [], |r| r.get(0))
            .unwrap();
        assert_eq!(orphans, 0);

        db.insert_fight(&sample_fight()).unwrap();
        db.clear_all().unwrap();
        assert_eq!(db.fight_count().unwrap(), 0);
    }

    #[test]
    fn selections_matching_preserves_list_filter_semantics() {
        let mut db = CombatDatabase::open_in_memory().unwrap();
        db.insert_fight(&sample_fight()).unwrap();
        let mut first_phase = sample_fight();
        first_phase.started_at = 10;
        first_phase.ended_at = 20;
        first_phase.boss_object_type = 100;
        first_phase.boss_name = "First Phase".to_string();
        first_phase.local_char_id = 1000;
        first_phase.encounter_id = Some("test_encounter".to_string());
        first_phase.encounter_run_id = Some("test-run".to_string());
        db.insert_fight(&first_phase).unwrap();

        let mut second_phase = first_phase.clone();
        second_phase.started_at = 30;
        second_phase.ended_at = 40;
        second_phase.boss_object_type = 200;
        second_phase.boss_name = "Second Phase".to_string();
        second_phase.local_char_id = 2000;
        db.insert_fight(&second_phase).unwrap();

        let assert_matches_list = |query: FightQuery| {
            let expected: Vec<FightSelection> = db
                .list_fights(&query, i64::MAX)
                .unwrap()
                .iter()
                .map(FightSummary::selection)
                .collect();
            assert_eq!(db.selections_matching(&query).unwrap(), expected);
        };

        assert_matches_list(FightQuery::default());
        assert_matches_list(FightQuery {
            groups: Some(vec!["adept".to_string()]),
            ..Default::default()
        });
        assert_matches_list(FightQuery {
            text: Some("first phase".to_string()),
            ..Default::default()
        });
        assert_matches_list(FightQuery {
            boss_object_type: Some(200),
            char_id: Some(1000),
            ..Default::default()
        });
        assert_matches_list(FightQuery {
            after: Some(20),
            ..Default::default()
        });
    }

    fn phase(
        boss_type: i32,
        name: &str,
        max_hp: i32,
        start_hp: i32,
        started_at: i64,
    ) -> FightRecord {
        FightRecord {
            id: started_at,
            started_at,
            ended_at: started_at + 1000,
            dungeon: "The Hive".to_string(),
            dungeon_entered_at: None,
            dungeon_modifiers: Vec::new(),
            map_seed: 0,
            boss_object_type: boss_type,
            boss_name: name.to_string(),
            boss_max_hp: max_hp,
            boss_start_hp: start_hp,
            local_object_id: 0,
            local_char_id: 0,
            killed: true,
            local_close_calls: 0,
            aux_member_count: None,
            spirits: 0,
            leisurely: false,
            petless: false,
            spectral_hm: false,
            shatters_hm: false,
            participants: vec![],
            boss_uptime_ms: 0,
            boosts: Vec::new(),
            abilities: Vec::new(),
        }
    }

    #[test]
    fn collapse_duplicate_boss_phases_folds_respawned_boss() {
        // The Hive: Queen Bee, then the Prismimic Defender recorded twice (full
        // HP + a low-HP tail from a respawned object). The duplicate 19249 rows
        // fold into one; distinct types and the Attacker stay separate.
        let phases = vec![
            phase(297, "Queen Bee", 100_000, 100_000, 1),
            phase(19247, "Prismimic", 61_875, 61_875, 2),
            phase(19249, "Prismimic", 50_625, 50_625, 3),
            phase(19249, "Prismimic", 50_625, 5_062, 4),
        ];
        let out = collapse_duplicate_boss_phases(&phases);
        assert_eq!(out.len(), 3);
        let defender: Vec<_> = out.iter().filter(|p| p.boss_object_type == 19249).collect();
        assert_eq!(defender.len(), 1);
        // Full-HP engagement is kept (max, not a sum of the two rows).
        assert_eq!(defender[0].boss_max_hp, 50_625);
        assert_eq!(defender[0].boss_start_hp, 50_625);
        assert!(defender[0].killed);
    }

    #[test]
    fn collapse_folds_towering_perfection_respawned_segments() {
        // Towering Perfection repeatedly splits, re-spawning the core (47909) and
        // its two segments (Lower 47916 / Upper 47917) as fresh objects. Every
        // duplicate same-(type, name) wave folds to one row per segment, leaving
        // at most three rows regardless of how many times the tower split.
        let phases = vec![
            phase(47917, "Upper Imperfection", 531_500, 531_500, 1),
            phase(47916, "Lower Imperfection", 531_500, 531_500, 2),
            phase(47916, "Lower Imperfection", 406_500, 406_500, 3),
            phase(47917, "Upper Imperfection", 406_500, 406_500, 4),
            phase(47917, "Upper Imperfection", 394_000, 394_000, 5),
            phase(47916, "Lower Imperfection", 394_000, 394_000, 6),
            phase(47909, "Towering Perfection", 888_000, 187_311, 7),
            phase(47909, "Towering Perfection", 513_000, 513_000, 8),
        ];
        let out = collapse_duplicate_boss_phases(&phases);
        assert_eq!(out.len(), 3);
        for otype in [47909, 47916, 47917] {
            assert_eq!(
                out.iter().filter(|p| p.boss_object_type == otype).count(),
                1
            );
        }
        let upper = out.iter().find(|p| p.boss_object_type == 47917).unwrap();
        assert_eq!(upper.boss_max_hp, 531_500);
    }

    #[test]
    fn collapse_duplicate_boss_phases_keeps_named_splits_apart() {
        // Kitsune Umi (20493) is dedup-prone but heals back into a Second Coming;
        // the differing name suffix must keep the two comings as separate rows.
        let phases = vec![
            phase(20493, "Kitsune Umi (First Coming)", 10_000, 10_000, 1),
            phase(20493, "Kitsune Umi (Second Coming)", 10_000, 10_000, 2),
        ];
        let out = collapse_duplicate_boss_phases(&phases);
        assert_eq!(out.len(), 2);
    }

    #[test]
    fn collapse_duplicate_boss_phases_keeps_multi_instance_bosses() {
        // Five Pentaract towers of the same type/name are genuinely distinct
        // bosses (not dedup-prone) and must not fold.
        let phases: Vec<FightRecord> = (0..5)
            .map(|i| phase(22019, "Pentaract Tower", 30_000, 30_000, i))
            .collect();
        let out = collapse_duplicate_boss_phases(&phases);
        assert_eq!(out.len(), 5);
    }

    #[test]
    fn ice_sculpture_restores_the_real_main_boss_and_reclassifies_old_rows() {
        let mut db = CombatDatabase::open_in_memory().unwrap();
        let mut run = |object_type: i32, name: &str, start: i64, end: i64| {
            let mut f = flawless_fight("Fungal Cavern", object_type, vec![]);
            f.boss_name = name.to_string();
            f.started_at = start;
            f.ended_at = end;
            f.killed = true;
            f.encounter_id = Some("dungeon_run".to_string());
            f.encounter_run_id = Some("ice-run".to_string());
            let id = db.insert_fight(&f).unwrap();
            id
        };
        let main_id = run(45712, "Crystal Cavern Boss", 1_000, 10_000);
        let easy_id = run(0x9b94, "Ice Sculpture", 15_000, 20_000);
        // The active run anchors on the real dungeon boss, not on the later
        // seasonal Ice Sculpture phase.
        let detail = db.encounter_detail("ice-run").unwrap().unwrap();
        assert_eq!(detail.anchor_object_type, 45712);
        let card = db.list_fights(&FightQuery::default(), 50).unwrap();
        assert_eq!(card[0].boss_object_type, 45712);

        // Old builds stored the Ice Sculpture under its dungeon's difficulty
        // band. Simulate a v71 database and verify the new repair reclassifies
        // existing rows to Seasonal and Special bosses.
        db.conn
            .execute(
                "UPDATE fights SET boss_group='adept' WHERE id=?1",
                params![easy_id],
            )
            .unwrap();
        let main_group: String = db
            .conn
            .query_row(
                "SELECT boss_group FROM fights WHERE id=?1",
                params![main_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_ne!(main_group, "seasonal_encounter");
        db.conn.execute_batch("PRAGMA user_version=71").unwrap();
        db.initialize(None).unwrap();
        finish_recurring_repairs(&mut db, None);
        let easy_group: String = db
            .conn
            .query_row(
                "SELECT boss_group FROM fights WHERE id=?1",
                params![easy_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(easy_group, "seasonal_encounter");
        let seasonal = db
            .list_fights(
                &FightQuery {
                    groups: Some(vec!["seasonal_encounter".to_string()]),
                    ..Default::default()
                },
                50,
            )
            .unwrap();
        assert!(seasonal.iter().any(|c| c.dungeon == "Fungal Cavern"));
    }

    #[test]
    fn moonlight_village_main_boss_is_the_last_dancer_to_fight() {
        let mut db = CombatDatabase::open_in_memory().unwrap();
        // Only one boss records damage at a time, so the dancer the party was
        // fighting last is the run's main boss -- even though Sage Genji (the
        // first dancer) flushes last here, and Umi is fought after the dance.
        let mut run = |object_type: i32, start: i64, end: i64| {
            let mut f = flawless_fight("Moonlight Village", object_type, vec![]);
            f.started_at = start;
            f.ended_at = end;
            f.killed = true;
            f.encounter_id = Some("dungeon_run".to_string());
            f.encounter_run_id = Some("mv-main".to_string());
            db.insert_fight(&f).unwrap();
        };
        run(20450, 1_000, 50_000); // Sage Genji, flushed after the dance
        run(20451, 11_000, 20_000); // Dancer Miko
        run(20452, 21_000, 30_000); // Drummer Kaguya, the final dancer
        run(20493, 60_000, 70_000); // Kitsune Umi, optional

        let card = &db.list_fights(&FightQuery::default(), 50).unwrap()[0];
        assert_eq!(
            card.boss_object_type, 20452,
            "the final dancer headlines, not the last row to finalize or Umi"
        );
        let detail = db.encounter_detail("mv-main").unwrap().unwrap();
        assert_eq!(detail.anchor_object_type, 20452);
        assert_eq!(detail.phases.len(), 4);
        assert!(
            detail.phases.iter().any(|p| p.boss_object_type == 20493),
            "Umi stays a phase of the card"
        );

        // A dancer-only run (Umi never engaged) headlines the same way.
        let mut only_dancers = flawless_fight("Moonlight Village", 20451, vec![]);
        only_dancers.started_at = 5_000;
        only_dancers.ended_at = 40_000;
        only_dancers.encounter_id = Some("dungeon_run".to_string());
        only_dancers.encounter_run_id = Some("mv-no-umi".to_string());
        db.insert_fight(&only_dancers).unwrap();
        let mut late_flush = flawless_fight("Moonlight Village", 20450, vec![]);
        late_flush.started_at = 1_000;
        late_flush.ended_at = 90_000;
        late_flush.encounter_id = Some("dungeon_run".to_string());
        late_flush.encounter_run_id = Some("mv-no-umi".to_string());
        db.insert_fight(&late_flush).unwrap();
        let cards = db.list_fights(&FightQuery::default(), 50).unwrap();
        let no_umi = cards
            .iter()
            .find(|c| c.encounter_run_id.as_deref() == Some("mv-no-umi"))
            .expect("dancer-only card");
        assert_eq!(no_umi.boss_object_type, 20451);
    }

    #[test]
    fn pick_anchor_demotes_ice_sculpture_below_real_boss() {
        // Easy (Adept) and Hard (Exaltation) Ice Sculptures spawn only after
        // the dungeon's main boss is defeated, so they must never headline it.
        for ice_sculpture in [0x9b94, 0x9bac] {
            let phases: Vec<PhaseStat> = vec![
                (99_999, 100_000, 100_000, true, 100), // real dungeon boss, ends first
                (ice_sculpture, 50_000, 50_000, true, 200), // Ice Sculpture, ends later
            ];
            assert_eq!(pick_anchor(&phases).unwrap().0, 99_999);
        }
    }

    #[test]
    fn pick_anchor_demotes_prismimic_below_real_boss() {
        // A Prismimic spawns after the dungeon boss dies, so it ends later -- but
        // it must not headline the run. The earlier real boss anchors instead.
        let phases: Vec<PhaseStat> = vec![
            (99_999, 100_000, 100_000, true, 100), // real dungeon boss, ends first
            (19_249, 50_625, 50_625, true, 200),   // Prismimic Defender, ends later
        ];
        assert_eq!(pick_anchor(&phases).unwrap().0, 99_999);

        // With no other boss, the Prismimic still anchors its own run.
        let only: Vec<PhaseStat> = vec![(19_247, 61_875, 61_875, true, 50)];
        assert_eq!(pick_anchor(&only).unwrap().0, 19_247);
    }

    #[test]
    fn pick_anchor_demotes_wanderer_below_real_boss() {
        // an event Wanderer spawns on the dungeon boss's death (e.g. in
        // Untaris after Tarul), so it ends later -- but the real dungeon boss must
        // headline the run, not the Wanderer.
        let phases: Vec<PhaseStat> = vec![
            (45_811, 200_000, 200_000, true, 100), // Tarul (Untaris), ends first
            (14_474, 90_000, 90_000, true, 250),   // The Wanderer, ends later
        ];
        assert_eq!(pick_anchor(&phases).unwrap().0, 45_811);

        // In its own dungeon (Hidden Interregnum) the Wanderer is the only boss,
        // so it still anchors the run.
        for wanderer in [14_474, 14_477, 17_391, 18_346] {
            let only: Vec<PhaseStat> = vec![(wanderer, 90_000, 90_000, true, 50)];
            assert_eq!(pick_anchor(&only).unwrap().0, wanderer);
        }
    }

    #[test]
    fn pick_anchor_demotes_optional_secondary_boss_below_real_boss() {
        // A dungeon's optional side boss (e.g. Calamity Crab in Deadwater Docks)
        // is often killed after the real main boss, so it ends later -- but the
        // true main boss must headline the run, not the optional side boss.
        let phases: Vec<PhaseStat> = vec![
            (2352, 200_000, 200_000, true, 100), // Jon Bilgewater (main), ends first
            (47_387, 90_000, 90_000, true, 250), // Calamity Crab (optional), ends later
        ];
        assert_eq!(pick_anchor(&phases).unwrap().0, 2352);

        // Oryx's Castle: Stone Guardians (main) outrank Janus (optional).
        let castle: Vec<PhaseStat> = vec![
            (3448, 150_000, 150_000, true, 100), // Stone Guardian (main)
            (8200, 60_000, 60_000, true, 300),   // Janus the Doorwarden (optional), ends later
        ];
        assert_eq!(pick_anchor(&castle).unwrap().0, 3448);

        // With no real main tracked, the optional boss still anchors over crates.
        let only: Vec<PhaseStat> = vec![
            (24_092, 40_000, 40_000, true, 100), // Horrific Creation (optional)
            (620, 1, 1, true, 200),              // Bilgewater's Booty (crate), ends later
        ];
        assert_eq!(pick_anchor(&only).unwrap().0, 24_092);
    }

    #[test]
    fn tomb_of_the_ancients_completes_only_when_all_three_bosses_killed() {
        // ToA (Nut 3366, Geb 3367, Bes 3368; Active Sarcophagus 3369,
        // Treasure Sarcophagus 3372). The card is Completed only when all three
        // main bosses are killed -- opening a Sarcophagus or clearing one/two
        // bosses must not mark it Completed.

        // Only the Treasure Sarcophagus was opened -> Escaped.
        let sarc_only: Vec<PhaseStat> = vec![(3372, 50_000, 50_000, true, 100)];
        assert!(!pick_anchor(&sarc_only).unwrap().3);

        // Only the Active Sarcophagus killed -> Escaped.
        let active_only: Vec<PhaseStat> = vec![(3369, 80_000, 80_000, true, 100)];
        assert!(!pick_anchor(&active_only).unwrap().3);

        // Two of three bosses killed (Geb missing) -> Escaped.
        let two_of_three: Vec<PhaseStat> = vec![
            (3366, 120_000, 120_000, true, 100), // Nut killed
            (3368, 120_000, 120_000, true, 200), // Bes killed
            (3372, 50_000, 50_000, true, 300),   // crate opened
        ];
        assert!(!pick_anchor(&two_of_three).unwrap().3);

        // Nut engaged but not killed, Geb + Bes killed -> Escaped.
        let one_escaped: Vec<PhaseStat> = vec![
            (3366, 120_000, 40_000, false, 100), // Nut escaped
            (3367, 120_000, 120_000, true, 200), // Geb killed
            (3368, 120_000, 120_000, true, 300), // Bes killed
        ];
        assert!(!pick_anchor(&one_escaped).unwrap().3);

        // All three main bosses killed (plus loot crate) -> Completed.
        let all_three: Vec<PhaseStat> = vec![
            (3366, 120_000, 120_000, true, 100), // Nut
            (3367, 120_000, 120_000, true, 200), // Geb
            (3368, 120_000, 120_000, true, 300), // Bes
            (3372, 50_000, 50_000, true, 400),   // Treasure Sarcophagus opened
        ];
        assert!(pick_anchor(&all_three).unwrap().3);
    }

    #[test]
    fn display_boss_name_disambiguates_prismimic_halves() {
        assert_eq!(display_boss_name(19_247, "Prismimic"), "Prismimic Attacker");
        assert_eq!(display_boss_name(19_249, "Prismimic"), "Prismimic Defender");
        assert_eq!(display_boss_name(297, "Queen Bee"), "Queen Bee");
    }

    #[test]
    fn collapse_folds_moonlight_village_sage_genji_multi_detection() {
        // A summoner MV run re-detects Sage Genji many times. Every
        // "Sage Genji" phase (type 20450) folds to one; the other dancers stay.
        let mut phases = vec![
            phase(20451, "Dancer Miko", 360_000, 360_000, 1),
            phase(20452, "Drummer Kaguya", 360_000, 360_000, 2),
            phase(20450, "Sage Genji", 360_000, 360_000, 3),
        ];
        for i in 0..15 {
            phases.push(phase(20450, "Sage Genji", 180_000, 180_000, 10 + i));
        }
        let out = collapse_duplicate_boss_phases(&phases);
        assert_eq!(out.len(), 3);
        let genji: Vec<_> = out.iter().filter(|p| p.boss_object_type == 20450).collect();
        assert_eq!(genji.len(), 1);
        assert_eq!(genji[0].boss_max_hp, 360_000);
    }

    #[test]
    fn boss_line_lists_bosses_in_facing_order_not_kill_order() {
        // A Moonlight Village run's three dancers are faced Miko -> Kaguya ->
        // Genji, but die within moments of each other in a different order. The
        // card must list them by the order they were faced (started_at), so
        // ordering by kill time (ended_at) would scramble them.
        let db = CombatDatabase::open_in_memory().unwrap();
        db.conn
            .execute_batch(
                r#"
            INSERT INTO encounter_runs (run_id, encounter_id, dungeon, started_at, ended_at, killed)
              VALUES ('mv-order', 'dungeon_run', 'Moonlight Village', 100, 360, 1);
            INSERT INTO fights
              (started_at, ended_at, dungeon, map_seed, boss_object_type, boss_name,
               boss_max_hp, boss_start_hp, local_object_id, local_char_id, killed,
               encounter_run_id, boss_group)
              VALUES
              (100, 300, 'Moonlight Village', 7, 20451, 'Dancer Miko',   360000, 360000, 9, 55, 1, 'mv-order', NULL),
              (150, 250, 'Moonlight Village', 7, 20452, 'Drummer Kaguya', 360000, 360000, 9, 55, 1, 'mv-order', NULL),
              (200, 360, 'Moonlight Village', 7, 20450, 'Sage Genji',     360000, 360000, 9, 55, 1, 'mv-order', NULL);
            "#,
            )
            .unwrap();

        let list = db.list_fights(&FightQuery::default(), 50).unwrap();
        assert_eq!(list.len(), 1);
        let names: Vec<&str> = list[0]
            .killed_bosses
            .iter()
            .map(|(_, n)| n.as_str())
            .collect();
        assert_eq!(names, vec!["Dancer Miko", "Drummer Kaguya", "Sage Genji"]);
    }

    #[test]
    fn marble_colossus_survival_phases_unify_in_card_and_search() {
        // The two Marble Colossus survival phases share an object type. On the
        // summary card and in the boss search suggestions they must collapse to
        // a single "Marble Colossus" (no phase suffix); the suffix is kept only
        // in the per-phase DPS breakdown.
        let db = CombatDatabase::open_in_memory().unwrap();
        db.conn
            .execute_batch(
                r#"
            INSERT INTO encounter_runs (run_id, encounter_id, dungeon, started_at, ended_at, killed)
              VALUES ('mc-run', 'dungeon_run', 'Lost Halls', 100, 400, 1);
            INSERT INTO fights
              (started_at, ended_at, dungeon, map_seed, boss_object_type, boss_name,
               boss_max_hp, boss_start_hp, local_object_id, local_char_id, killed,
               encounter_run_id, boss_group)
              VALUES
              (100, 250, 'Lost Halls', 7, 45073, 'Marble Colossus (Pre-survival)',  100000, 100000, 9, 55, 1, 'mc-run', NULL),
              (260, 400, 'Lost Halls', 7, 45073, 'Marble Colossus (Post-survival)', 100000, 100000, 9, 55, 1, 'mc-run', NULL);
            "#,
            )
            .unwrap();

        let list = db.list_fights(&FightQuery::default(), 50).unwrap();
        assert_eq!(list.len(), 1);
        let names: Vec<&str> = list[0]
            .killed_bosses
            .iter()
            .map(|(_, n)| n.as_str())
            .collect();
        assert_eq!(
            names,
            vec!["Marble Colossus"],
            "card shows one unsuffixed boss"
        );

        let bosses = db.distinct_bosses().unwrap();
        let marble: Vec<&(i32, String)> = bosses.iter().filter(|(t, _)| *t == 45073).collect();
        assert_eq!(marble.len(), 1, "search lists Marble Colossus once");
        assert_eq!(marble[0].1, "Marble Colossus");
    }
}
