//! Combat tracking coordinator.
//!
//! Wires the pure [`CombatTracker`] engine to the [`CombatDatabase`] and exposes
//! the same event hooks the processor already calls for loot. Completed fights
//! are persisted here and kept briefly in memory for logging / later UI use.

use super::database::CombatDatabase;
use super::tracker::{is_groupable_dungeon, normalize_dungeon, CombatTracker};
use super::types::{CompletedFight, FightParticipant, FightSelection, LiveFightSnapshot};
use crate::assets::boss_group;
use crate::protocol::data::ObjectStatusData;
use crate::settings::CombatHistorySettings;

/// Coordinates fight reconstruction and persistence.
pub struct CombatManager {
    tracker: CombatTracker,
    database: Option<CombatDatabase>,
    /// Which boss groups / solo fights are recorded. A snapshot pushed from the
    /// UI settings; defaults to tracking everything.
    history_settings: CombatHistorySettings,
    /// Per-character authoritative lifetime award totals awaiting drain by the
    /// processor into the character cache.
    /// `char_id -> (lone, last, most)`.
    pending_stat_awards: std::collections::HashMap<i32, (i64, i64, i64)>,
    /// Per-character lifetime close-call totals summed from the persisted fight
    /// cards, awaiting drain by the processor. Applied as a monotonic backfill
    /// (raising a tally, never lowering it). `char_id -> total`.
    pending_close_call_totals: std::collections::HashMap<i32, i64>,
    /// In-flight per-dungeon time accumulator for the current run. Set on the
    /// map change that enters a groupable dungeon, updated as bosses die, and
    /// flushed into `dungeon_time_totals` on the next map change / disconnect.
    dungeon_timer: Option<DungeonRunTimer>,
    /// The most recently flushed run's `(map_seed, elapsed_ms)`, awaiting drain
    /// by the processor so the Live Feed timer can settle to the committed value.
    pending_dungeon_freeze: Option<(i32, i64)>,
    /// Realm-event encounters whose card should latch Completed because a loot
    /// bag from their core boss was seen this instance, keyed by
    /// `(map_seed, encounter_id)`. Loot usually drops before the escaped segment
    /// fights persist, so the signal is buffered and re-applied on every persist;
    /// cleared on map change. See [`crate::assets::encounter_loot_completes`].
    pending_loot_completions: std::collections::HashSet<(i32, &'static str)>,
    /// Escaped main-boss fights a bag proves were killed, keyed by
    /// `(map_seed, boss_type, drop timestamp)`. A guaranteed bag means the boss
    /// died even when its kill was never observed (the bag holds the boss's Mark,
    /// or the boss is one whose bag alone is proof — see
    /// [`crate::assets::bag_proves_boss_killed`]). Like the loot completions
    /// above, the bag can register before the fight persists, so the signal is
    /// buffered and re-applied on every persist; cleared on map change. See
    /// [`CombatDatabase::mark_boss_killed_by_loot`].
    pending_kill_proofs: std::collections::HashSet<(i32, i32, i64)>,
    /// Stored cards that changed without a new fight being recorded (loot bags
    /// completing escaped fights and encounter runs). An open Combat History
    /// view only polls the fight count, so the processor drains these to tell it
    /// to re-read its summaries.
    pending_history_changes: Vec<FightSelection>,
    pending_persisted_fights: bool,
    loot_path: Option<std::path::PathBuf>,
    totals_sync_cursor: Option<i32>,
    maintenance_log: crate::maintenance::MaintenanceLog,
    /// True when unprocessed death broadcasts may exist (startup catch-up or new arrival).
    has_unprocessed_death_broadcasts: bool,
    /// Earliest timestamp (ms) to run the next remote-death repair pass (throttled to 1 s).
    next_death_repair_at: i64,
    /// Earliest timestamp (ms) for coarse hourly DB housekeeping (retention pruning).
    next_housekeeping_at: i64,
}

/// Tracks the current dungeon run so its elapsed time can be accumulated into
/// the running per-dungeon counter, independent of the Combat History toggles.
struct DungeonRunTimer {
    /// Normalized dungeon / map name.
    dungeon: String,
    /// Map seed (fp) of the instance, used to target the matching Live Feed row.
    map_seed: i32,
    /// When the local player entered the instance (epoch millis).
    entered_at: i64,
    /// Latest killed non-add-on boss death (epoch millis); the run's upper
    /// bound when a boss was defeated. `None` if no boss was killed yet.
    boss_death: Option<i64>,
}

impl Default for CombatManager {
    fn default() -> Self {
        Self::new()
    }
}

impl CombatManager {
    /// Create a manager with no database (in-memory only).
    pub fn new() -> Self {
        Self {
            tracker: CombatTracker::new(),
            database: None,
            history_settings: CombatHistorySettings::default(),
            pending_stat_awards: std::collections::HashMap::new(),
            pending_close_call_totals: std::collections::HashMap::new(),
            dungeon_timer: None,
            pending_dungeon_freeze: None,
            pending_loot_completions: std::collections::HashSet::new(),
            pending_kill_proofs: std::collections::HashSet::new(),
            pending_history_changes: Vec::new(),
            pending_persisted_fights: false,
            loot_path: None,
            totals_sync_cursor: Some(i32::MIN),
            maintenance_log: crate::maintenance::MaintenanceLog::default(),
            has_unprocessed_death_broadcasts: false,
            next_death_repair_at: 0,
            next_housekeeping_at: 0,
        }
    }

    /// Open (or create) the combat database for persistence at an explicit path.
    /// `loot_path` pairs it with the loot-history DB for deferred completion
    /// repairs.
    /// Logs and continues without persistence on failure.
    pub fn open_database(&mut self, path: &std::path::Path, loot_path: Option<&std::path::Path>) {
        match CombatDatabase::open_writer_with_loot(path, loot_path) {
            Ok(db) => {
                self.maintenance_log = crate::maintenance::MaintenanceLog::default();
                self.database = Some(db);
                self.loot_path = loot_path.map(std::path::Path::to_path_buf);
                self.has_unprocessed_death_broadcasts = true;
                self.next_death_repair_at = 0;
                self.next_housekeeping_at = 0;
                tracing::debug!("[COMBAT] Combat history database opened");
            }
            Err(e) => {
                tracing::error!("[COMBAT] Failed to open combat database: {}", e);
            }
        }
    }

    /// Open (or create) the combat database, propagating the failure instead of
    /// degrading to in-memory. Selected-profile startup opens the combat writer
    /// before the loot writer (the loot backfill consults the combat DB) and
    /// must not silently continue without persistence. `loot_path` pairs it with
    /// the loot-history DB for deferred completion repairs.
    pub fn open_database_strict(
        &mut self,
        path: &std::path::Path,
        loot_path: Option<&std::path::Path>,
    ) -> Result<(), rusqlite::Error> {
        let db = CombatDatabase::open_writer_with_loot(path, loot_path)?;
        self.maintenance_log = crate::maintenance::MaintenanceLog::default();
        self.database = Some(db);
        self.loot_path = loot_path.map(std::path::Path::to_path_buf);
        self.has_unprocessed_death_broadcasts = true;
        self.next_death_repair_at = 0;
        self.next_housekeeping_at = 0;
        tracing::debug!("[COMBAT] Combat history database opened (strict)");
        Ok(())
    }

    /// Snapshot before capture starts so legacy loot cannot borrow new fights.
    pub fn historical_fight_cutoff(&self) -> Result<Option<i64>, rusqlite::Error> {
        self.database
            .as_ref()
            .map(CombatDatabase::historical_fight_cutoff)
            .transpose()
    }

    pub fn has_legacy_repairs(&self) -> Result<bool, rusqlite::Error> {
        match self.database.as_ref() {
            Some(db) => db.has_legacy_repairs(),
            None => Ok(false),
        }
    }

    pub fn loot_completion_repairs_complete(&self) -> Result<bool, rusqlite::Error> {
        match self.database.as_ref() {
            Some(db) => db.loot_completion_repairs_complete(),
            None => Ok(false),
        }
    }

    /// Run only after the UI is usable, between capture batches.
    pub fn historical_maintenance_batch(
        &mut self,
        char_ids: &[i32],
    ) -> Result<(bool, bool), rusqlite::Error> {
        let Some(db) = self.database.as_mut() else {
            return Ok((false, false));
        };
        let mut batch = db
            .historical_repair_batch_logged(self.loot_path.as_deref(), &mut self.maintenance_log)?;
        self.pending_stat_awards.extend(batch.stat_awards);
        self.pending_close_call_totals.extend(batch.close_calls);
        if !batch.pending {
            if db.read_compat_epoch().unwrap_or(0) < crate::compat::CURRENT_EPOCH
                && db.pending_work().is_ok_and(|summary| summary.is_complete())
            {
                if let Err(err) = db.stamp_compat_epoch(crate::compat::CURRENT_EPOCH) {
                    tracing::warn!("[COMPAT] Failed to stamp active combat DB: {err}");
                }
            }
            if let Some(cursor) = self.totals_sync_cursor {
                let mut ids: Vec<_> = char_ids.iter().copied().filter(|id| *id > cursor).collect();
                ids.sort_unstable();
                ids.dedup();
                ids.truncate(16);
                let restored = db.persisted_combat_totals(&ids)?;
                self.pending_stat_awards.extend(restored.stat_awards);
                self.pending_close_call_totals.extend(restored.close_calls);
                self.totals_sync_cursor = ids.last().copied();
                batch.pending = self.totals_sync_cursor.is_some();
            }
        }
        Ok((batch.history_changed, batch.pending))
    }

    /// Checkpoint and close the combat database. No-op in in-memory mode.
    pub fn close(&mut self) -> Result<(), rusqlite::Error> {
        match self.database.take() {
            Some(db) => db.close(),
            None => Ok(()),
        }
    }

    /// Drain the authoritative per-character lifetime award totals staged since
    /// the last call (Lone fighter / Last hero standing / Most damage taken).
    pub fn take_pending_stat_awards(&mut self) -> std::collections::HashMap<i32, (i64, i64, i64)> {
        std::mem::take(&mut self.pending_stat_awards)
    }

    fn reconcile_awards_for_selections(&mut self, selections: &[FightSelection]) {
        let Some(db) = self.database.as_mut() else {
            return;
        };
        match db.reconcile_stat_awards_for_selections(selections) {
            Ok(totals) => self.pending_stat_awards.extend(totals),
            Err(e) => tracing::error!(
                "[COMBAT] Failed to reconcile changed stat awards; queued for retry: {}",
                e
            ),
        }
    }

    /// Reconcile the per-character lifetime close-call totals for the affected
    /// characters from the indexed `fight_close_calls` ledger and stage them
    /// for the processor to backfill onto the character cache.
    fn reconcile_close_calls_for_chars(&mut self, char_ids: &std::collections::HashSet<i32>) {
        if char_ids.is_empty() {
            return;
        }
        if let Some(db) = self.database.as_ref() {
            match db.reconcile_close_calls_for_chars(char_ids) {
                Ok(totals) => self.pending_close_call_totals.extend(totals),
                Err(e) => tracing::error!("[COMBAT] Failed to reconcile close calls: {}", e),
            }
        }
    }

    /// Drain the per-character lifetime close-call totals staged since the last
    /// call.
    pub fn take_pending_close_call_totals(&mut self) -> std::collections::HashMap<i32, i64> {
        std::mem::take(&mut self.pending_close_call_totals)
    }

    /// Access the underlying engine (for tests / inspection).
    pub fn tracker(&self) -> &CombatTracker {
        &self.tracker
    }

    /// Access the underlying engine mutably, for state the manager itself does not
    /// route (a Blood Ritual or Crucible switch, which the API reports rather than
    /// the wire).
    pub fn tracker_mut(&mut self) -> &mut CombatTracker {
        &mut self.tracker
    }

    /// Drain the lifetime close-call counter accumulated in the tracker since the
    /// last call.
    pub fn take_pending_close_calls(&mut self) -> u32 {
        self.tracker.take_pending_close_calls()
    }

    /// Drain the most recently flushed dungeon run's `(map_seed, elapsed_ms)` so
    /// the Live Feed timer can settle to the committed per-run value.
    pub fn take_dungeon_freeze(&mut self) -> Option<(i32, i64)> {
        self.pending_dungeon_freeze.take()
    }

    /// Replace the combat-history tracking settings (pushed from the UI when the
    /// user changes them). Affects only fights recorded after this call.
    pub fn set_history_settings(&mut self, settings: CombatHistorySettings) {
        self.history_settings = settings;
    }

    /// Whether a completed fight should be recorded given the current settings.
    /// Solo fights (only the local player) are gated by `track_solo`; every fight
    /// with a curated boss group is gated by that group's toggle. Fights that map
    /// to no group are always recorded.
    fn should_record(&self, fight: &CompletedFight) -> bool {
        self.tracks_fight(
            &fight.dungeon,
            fight.boss_object_type,
            &fight.boss_name,
            &fight.participants,
        )
    }

    fn tracks_fight(
        &self,
        dungeon: &str,
        boss_object_type: i32,
        boss_name: &str,
        participants: &[FightParticipant],
    ) -> bool {
        let s = &self.history_settings;
        let has_others = participants
            .iter()
            .any(|p| !p.is_local && !p.name.trim().is_empty());
        if !has_others && !s.track_solo {
            return false;
        }
        match boss_group(dungeon, boss_object_type, boss_name) {
            Some(group) => s.tracks(group),
            None => true,
        }
    }

    /// The Live Combat overlay's fights: only those Combat History would record
    /// under the current settings.
    pub fn live_snapshots(&self, now_ms: i64) -> Vec<std::sync::Arc<LiveFightSnapshot>> {
        self.tracker.live_snapshots_where(now_ms, |fight| {
            self.tracks_fight(
                &fight.dungeon,
                fight.boss_object_type,
                &fight.boss_name,
                &fight.participants,
            )
        })
    }

    // --- Event hooks (mirrors the loot tracker call sites in the processor) ---

    /// Local player loaded into a map.
    pub fn on_player_loaded(&mut self, object_id: i32, char_id: i32) {
        self.tracker.on_player_loaded(object_id, char_id);
    }

    /// Set the local player's shot damage multipliers (exaltation mastery x the
    /// seasonal Crucible/Blood Ritual multipliers). The app resolves them from
    /// the character's data and must push them on character load and whenever
    /// the mastery or the seasonal definitions change, because they never appear
    /// in the packet stream the combat engine reads.
    pub fn set_shot_damage_bonus(&mut self, bonus: crate::stats::derived::ShotDamageBonus) {
        self.tracker.set_shot_damage_bonus(bonus);
    }

    /// The shot damage multipliers currently applied to self-computed shots.
    pub fn shot_damage_bonus(&self) -> crate::stats::derived::ShotDamageBonus {
        self.tracker.shot_damage_bonus()
    }

    /// Entered a new map with its dungeon modifier tokens (empty outside modded
    /// dungeons).
    pub fn on_map_change(
        &mut self,
        map_name: &str,
        map_seed: i32,
        time_ms: i64,
        modifiers: &[String],
    ) {
        let finished = self
            .tracker
            .on_map_change(map_name, map_seed, time_ms, modifiers);
        self.persist(finished);
        // The escaped segment fights of a loot-completed realm event persist here
        // (on leaving the realm), so apply any buffered loot completions before
        // the signal is dropped, then clear it for the next instance.
        self.apply_pending_loot_completions();
        self.pending_loot_completions.clear();
        self.apply_pending_kill_proofs();
        self.pending_kill_proofs.clear();
        // Close out the run we just left, then arm a timer if the new map is a
        // groupable dungeon instance (Realm / Nexus / hubs are excluded).
        self.flush_dungeon_timer(time_ms);
        let normalized = normalize_dungeon(map_name);
        self.dungeon_timer = is_groupable_dungeon(&normalized).then(|| DungeonRunTimer {
            dungeon: normalized,
            map_seed,
            entered_at: time_ms,
            boss_death: None,
        });
    }

    /// A loot bag was attributed to a mob. Realm events whose core boss can drop
    /// its bag without ever being seen dying (Towering Perfection) latch their
    /// card to Completed on the bag, even when only the segments were damaged.
    ///
    /// Moonlight Village is the same shape: its bosses floor invulnerable, so a
    /// bag recorded in the instance is what clears them (or Kitsune Umi, for her
    /// dropper's loot). The finalized fights are persisted here.
    ///
    /// A bag whose contents prove the boss died — its Mark, or the guaranteed bag
    /// of a boss that drops none (Lair of Shaitan's Head, [`BAG_PROVES_KILL`]) —
    /// completes the closest still-escaped fight of that boss, so a kill that was
    /// never observed (the local player left the fight before the killing blow, a
    /// party-scaled burst kill, or a late join) is not stuck as Escaped.
    /// `item_ids` are the bag's contents.
    ///
    /// [`BAG_PROVES_KILL`]: crate::assets::bag_proves_boss_killed
    pub fn on_boss_loot(&mut self, mob_type: i32, map_seed: i32, time_ms: i64, item_ids: &[i32]) {
        if map_seed == 0 {
            return;
        }
        let proves_kill = mob_type > 0
            && (crate::loot::bag_has_boss_mark(item_ids)
                || crate::assets::bag_proves_boss_killed(mob_type)
                // A boss's own bag proves it died even without a Mark: the bag is
                // attributed to the entity the local player hit that left the map
                // nearest it, which is that boss's death (see
                // `AssetManager::bag_attribution_proves_kill`). Bosses killed out of
                // sight are exactly the case: their fight is suspended as a despawn
                // and stored Escaped, with the bag as the only proof of the kill.
                || crate::assets::get_asset_manager().bag_attribution_proves_kill(mob_type));
        if proves_kill {
            self.pending_kill_proofs
                .insert((map_seed, mob_type, time_ms));
            // The fight is usually already persisted (the bag lands after the
            // boss died); the buffer covers loot that arrives first.
            self.apply_pending_kill_proofs();
        }
        let mv_finished = self.tracker.on_instance_loot(mob_type, map_seed, time_ms);
        if !mv_finished.is_empty() {
            self.persist(mv_finished);
        }
        if let Some(enc_id) = crate::assets::encounter_loot_completes(mob_type) {
            self.pending_loot_completions.insert((map_seed, enc_id));
            // The run may already be persisted (bag walked over after the segments
            // finalized); mark it now. Buffering also covers the common
            // loot-before-persist ordering, re-applied on the next persist.
            self.apply_pending_loot_completions();
        }
    }

    /// The group activated Moonlight Village's Leisurely Mode by consuming a Tofu
    /// Delicacy (announced with a server notification). The run's fights are
    /// labelled with it on the card.
    pub fn on_mv_leisurely_mode(&mut self) {
        self.tracker.on_mv_leisurely_mode();
    }

    /// Latch `killed` on every persisted encounter run matching a buffered
    /// loot-completion signal. Idempotent: a run stays killed once set. The
    /// completed runs' awards are reconciled and the change is queued for the
    /// Combat History view, which cannot see it through the fight count.
    fn apply_pending_loot_completions(&mut self) {
        let Some(db) = self.database.as_mut() else {
            return;
        };
        let mut changed: Vec<FightSelection> = Vec::new();
        for &(map_seed, enc_id) in &self.pending_loot_completions {
            match db.mark_encounter_killed_by_loot(map_seed, enc_id) {
                Ok(selections) => changed.extend(selections),
                Err(e) => tracing::warn!("[COMBAT] loot-completion update failed: {}", e),
            }
        }
        self.note_history_changes(changed);
    }

    /// Latch `killed` on the escaped fight each buffered bag proves died.
    /// Idempotent: a fight stays killed once set, and a signal is kept until it
    /// completes a fight, so loot that lands before its fight is persisted still
    /// applies once it is. A failed update keeps its signal too: a transient
    /// write error must not lose the proof, so the next persist or map change
    /// retries it. The completed fights' awards are reconciled and the change is
    /// queued for the Combat History view, which cannot see it through the fight
    /// count.
    fn apply_pending_kill_proofs(&mut self) {
        let Some(db) = self.database.as_mut() else {
            return;
        };
        let mut changed: Vec<FightSelection> = Vec::new();
        let mut remaining = std::collections::HashSet::new();
        for &(map_seed, boss_type, timestamp) in &self.pending_kill_proofs {
            match db.mark_boss_killed_by_loot(map_seed, boss_type, timestamp) {
                // The bag found its fight and completed it.
                Ok(Some(selection)) => changed.push(selection),
                // Loot that landed before its fight was persisted: wait for it.
                Ok(None) => {
                    remaining.insert((map_seed, boss_type, timestamp));
                }
                // Keep the proof so the next lifecycle retries the write.
                Err(e) => {
                    tracing::warn!("[COMBAT] loot kill-proof update failed: {}", e);
                    remaining.insert((map_seed, boss_type, timestamp));
                }
            }
        }
        self.pending_kill_proofs = remaining;
        self.note_history_changes(changed);
    }

    /// Reconcile the awards of cards that changed without a new fight, and queue
    /// them so the processor can refresh an open Combat History view.
    fn note_history_changes(&mut self, changed: Vec<FightSelection>) {
        if changed.is_empty() {
            return;
        }
        self.reconcile_awards_for_selections(&changed);
        self.pending_history_changes.extend(changed);
    }

    /// Drain the stored cards that changed since the last call, so the UI can
    /// re-read its summaries (a loot completion adds no fight, so the fight-count
    /// poll cannot see it).
    pub fn take_pending_history_changes(&mut self) -> Vec<FightSelection> {
        std::mem::take(&mut self.pending_history_changes)
    }

    /// Returns whether one or more fights were successfully persisted to the
    /// combat database since the last call.
    pub fn take_persisted_fights_dirty(&mut self) -> bool {
        std::mem::take(&mut self.pending_persisted_fights)
    }

    /// Disconnected from the server.
    pub fn on_disconnect(&mut self, time_ms: i64) {
        let finished = self.tracker.on_disconnect(time_ms);
        self.persist(finished);
        self.flush_dungeon_timer(time_ms);
    }

    /// A new object spawned (`Update`).
    pub fn on_object_spawn(
        &mut self,
        object_id: i32,
        object_type: i32,
        status: &ObjectStatusData,
        time_ms: i64,
    ) {
        self.tracker
            .on_object_spawn(object_id, object_type, status, time_ms);
    }

    /// An existing object's stats changed (`NewTick`).
    pub fn on_object_status(&mut self, object_id: i32, status: &ObjectStatusData, time_ms: i64) {
        let finished = self.tracker.on_object_status(object_id, status, time_ms);
        self.persist(finished);
    }

    /// An object was removed from the world (`Update` drop).
    pub fn on_object_removed(&mut self, object_id: i32, time_ms: i64) {
        if let Some(fight) = self.tracker.on_object_removed(object_id, time_ms) {
            self.persist(vec![fight]);
        }
    }

    /// A boss taunt (`TextPacket` from the boss's own object id) arrived. Drives
    /// the Marble Colossus survival-phase split off its authoritative
    /// second-coming taunt, persisting the finalized pre-survival segment.
    pub fn on_boss_text(
        &mut self,
        object_id: i32,
        speaker: Option<&str>,
        text: &str,
        time_ms: i64,
    ) {
        let finished = self.tracker.on_boss_text(object_id, speaker, text, time_ms);
        self.persist(finished);
    }

    /// The local player died (`CharacterDied`). Buffers the death so the
    /// finalizing fight can mark the local participant as dead.
    pub fn on_local_death(&mut self, char_id: i32, gravestone_type: i32, time_ms: i64) {
        self.tracker
            .on_local_death(char_id, gravestone_type, time_ms);
        // A local death ends the run: count entry -> death (or entry -> the boss
        // kill that preceded it). The following nexus/disconnect flush is a no-op.
        self.flush_dungeon_timer(time_ms);
    }

    /// A remote player died, parsed from the server `PlayerDeath` notification
    /// (`s.death`). `grave_type` is the notification's `picture_type`. Buffers
    /// the death by name so the finalizing fight marks that participant as dead;
    /// the raw notification is persisted on the next tick (see
    /// `persist_death_broadcasts`).
    pub fn on_remote_death(
        &mut self,
        player_name: &str,
        killer: &str,
        grave_type: i32,
        time_ms: i64,
    ) {
        self.tracker
            .on_remote_death(player_name, killer, grave_type, time_ms);
    }

    /// Incoming `DamagePacket`: `attacker_id` dealt `amount` to `target_id`.
    pub fn on_damage(&mut self, target_id: i32, attacker_id: i32, amount: i64, time_ms: i64) {
        self.tracker
            .on_damage(target_id, attacker_id, amount, time_ms);
    }

    /// Outgoing local `EnemyHit` on `target_id` by bullet `bullet_id`. `shooter_id`
    /// is the firing entity (local player or a summon); `main_id` the owning player.
    pub fn on_local_hit(
        &mut self,
        target_id: i32,
        bullet_id: i16,
        shooter_id: i32,
        main_id: i32,
        time_ms: i64,
    ) {
        self.tracker
            .on_local_hit(target_id, bullet_id, shooter_id, main_id, time_ms);
    }

    /// Outgoing local `PlayerShoot`: rolls the shot's damage for later hit
    /// correlation. Must be called for every local shot to keep the RNG in sync.
    pub fn on_local_shot(
        &mut self,
        weapon_id: i32,
        projectile_id: i32,
        bullet_id: i16,
        client_time: i32,
        shot_x: f32,
        shot_y: f32,
        angle: f32,
        time_ms: i64,
    ) {
        self.tracker.on_local_shot(
            weapon_id,
            projectile_id,
            bullet_id,
            client_time,
            shot_x,
            shot_y,
            angle,
            time_ms,
        );
    }

    /// Incoming `ServerPlayerShoot`: a summon/ally shot with server-precomputed
    /// damage. Learns summon ownership and stashes the local player's own summon
    /// damage for later hit correlation.
    pub fn on_ally_shot(
        &mut self,
        owner_id: i32,
        summoner_id: i32,
        bullet_id: i16,
        bullet_count: i8,
        damage: i16,
        container_type: i32,
        bullet_type: i8,
    ) {
        self.tracker.on_ally_shot(
            owner_id,
            summoner_id,
            bullet_id,
            bullet_count,
            damage,
            container_type,
            bullet_type,
        );
    }

    /// Incoming `EnemyShoot`: stashes the enemy projectile's pre-defense damage so
    /// a later local `PlayerHit` can estimate the local player's damage taken.
    pub fn on_enemy_shot(
        &mut self,
        owner_id: i32,
        bullet_id: i16,
        bullet_type: u8,
        damage: i16,
        num_shots: u8,
    ) {
        self.tracker
            .on_enemy_shot(owner_id, bullet_id, bullet_type, damage, num_shots);
    }

    /// Outgoing local `PlayerHit`: the local player was hit by `enemy_id`'s bullet
    /// `bullet_id`. Estimates and records the local player's damage taken.
    pub fn on_player_hit(&mut self, bullet_id: i16, enemy_id: i32, time_ms: i64) {
        self.tracker.on_player_hit(bullet_id, enemy_id, time_ms);
    }

    /// Outgoing local `UseItem`: opens a Knight-shield damage-reduction window
    /// when the used item is a shield, and self-computes orb ability damage
    /// centered on the throw position `(x, y)`.
    pub fn on_use_item(&mut self, item_id: i32, x: f32, y: f32, use_item_flag: i32, time_ms: i64) {
        self.tracker
            .on_use_item(item_id, x, y, use_item_flag, time_ms);
    }

    /// Periodic tick: finalize killed / timed-out fights.
    pub fn on_tick(&mut self, time_ms: i64) {
        #[cfg(feature = "latency-diagnostics")]
        let started = std::time::Instant::now();
        self.persist_death_broadcasts(time_ms);
        let finished = self.tracker.on_tick(time_ms);
        #[cfg(feature = "latency-diagnostics")]
        let fight_count = finished.len();
        #[cfg(feature = "latency-diagnostics")]
        let participant_count = finished
            .iter()
            .map(|fight| fight.participant_count())
            .sum::<usize>();
        self.persist(finished);
        #[cfg(feature = "latency-diagnostics")]
        {
            let duration = started.elapsed();
            if duration >= std::time::Duration::from_millis(100) {
                tracing::warn!(
                    "[LATENCY][STORAGE] operation=combat_on_tick_and_persist duration_ms={} \
                     fight_count={} participant_count={}",
                    duration.as_millis(),
                    fight_count,
                    participant_count
                );
            }
        }
    }

    /// Persist the death broadcasts observed since the last tick, then apply them
    /// to already-stored fights.
    ///
    /// A broadcast can arrive after the fight containing the death was written:
    /// concurrent phases are recorded up to a few hundred ms apart, so a burst of
    /// deaths at the end of a clear can be announced in that gap. The repair pass
    /// corrects those rows, and running it per drain also keeps the live session
    /// consistent without waiting for a restart.
    fn persist_death_broadcasts(&mut self, now_ms: i64) {
        const DEATH_REPAIR_RETRY_MS: i64 = 1_000;
        const HOUSEKEEPING_INTERVAL_MS: i64 = 60 * 60 * 1_000;

        // Broadcasts stay queued while no database is open so nothing is lost
        // before the account's history is available.
        let Some(db) = self.database.as_mut() else {
            return;
        };
        let pending = self.tracker.take_pending_death_broadcasts();
        if !pending.is_empty() {
            let batch: Vec<(&str, &str, i32, i64)> = pending
                .iter()
                .map(|b| (b.player.as_str(), b.killer.as_str(), b.grave_type, b.time))
                .collect();
            if let Err(e) = db.insert_death_broadcasts(&batch) {
                tracing::error!("[COMBAT] Failed to persist death broadcasts: {}", e);
                return;
            }
            self.has_unprocessed_death_broadcasts = true;
            self.next_death_repair_at = 0;
        }
        if self.has_unprocessed_death_broadcasts && now_ms >= self.next_death_repair_at {
            match db.repair_remote_deaths() {
                Ok(repaired) => {
                    if repaired > 0 {
                        tracing::debug!(
                            "[COMBAT] Applied {} stored death broadcast(s), repaired {} participant(s)",
                            pending.len(),
                            repaired
                        );
                    }
                    self.has_unprocessed_death_broadcasts =
                        db.has_unprocessed_death_broadcasts().unwrap_or(true);
                    self.next_death_repair_at = now_ms.saturating_add(DEATH_REPAIR_RETRY_MS);
                }
                Err(e) => {
                    tracing::error!("[COMBAT] Failed to repair remote deaths: {}", e);
                    self.next_death_repair_at = now_ms.saturating_add(DEATH_REPAIR_RETRY_MS);
                }
            }
        }
        if now_ms >= self.next_housekeeping_at {
            if let Err(e) = db.prune_old_death_broadcasts() {
                tracing::error!("[COMBAT] Failed to prune old death broadcasts: {}", e);
            }
            self.next_housekeeping_at = now_ms.saturating_add(HOUSEKEEPING_INTERVAL_MS);
        }
    }

    fn persist(&mut self, fights: Vec<CompletedFight>) {
        let mut changed_cards = std::collections::HashSet::new();
        let mut close_call_chars = std::collections::HashSet::new();
        for fight in fights {
            // Advance the current dungeon run's upper bound as real bosses die,
            // independent of whether the fight is tracked in Combat History.
            self.note_boss_death(&fight);
            let recorded = self.should_record(&fight);
            let outcome = if recorded { "recorded" } else { "untracked" };
            let (you_dmg, you_hits, provenance) = fight
                .participants
                .iter()
                .find(|p| p.is_local)
                .map(|me| (me.damage, me.hits, me.provenance.as_str()))
                .unwrap_or((0, 0, "none"));
            tracing::debug!(
                "[COMBAT] Fight {outcome}: boss='{}' dungeon='{}' killed={} duration={}s participants={} total_dmg={} you_dmg={} hits={} provenance={} tracked={}",
                fight.boss_name,
                fight.dungeon,
                fight.killed,
                fight.duration_ms() / 1000,
                fight.participant_count(),
                fight.total_damage(),
                you_dmg,
                you_hits,
                provenance,
                recorded,
            );
            if !recorded {
                continue;
            }
            if let Some(db) = self.database.as_mut() {
                match db.insert_fight(&fight) {
                    Ok(fight_id) => {
                        if fight.local_close_calls > 0 && fight.local_char_id != 0 {
                            close_call_chars.insert(fight.local_char_id);
                        }
                        let selection = fight
                            .encounter_run_id
                            .as_ref()
                            .map_or(FightSelection::Single(fight_id), |run_id| {
                                FightSelection::Encounter(run_id.clone())
                            });
                        changed_cards.insert(selection);
                    }
                    Err(e) => {
                        tracing::error!("[COMBAT] Failed to persist fight: {}", e);
                    }
                }
            }
        }
        // A newly recorded fight may complete a qualifying card; award it now.
        if !changed_cards.is_empty() {
            self.pending_persisted_fights = true;
            // A buffered loot bag (Towering Perfection core) latches Completed on
            // the escaped segment run that was just persisted. Loot-completed
            // encounters are currently non-Exaltation; if that changes, include
            // every affected run in `changed_cards`.
            self.apply_pending_loot_completions();
            self.apply_pending_kill_proofs();
            let changed_cards: Vec<FightSelection> = changed_cards.into_iter().collect();
            self.reconcile_awards_for_selections(&changed_cards);
            self.reconcile_close_calls_for_chars(&close_call_chars);
        }
    }

    /// Advance the current dungeon run's boss-death upper bound when a real
    /// (non-add-on) boss is killed inside the instance this timer belongs to.
    fn note_boss_death(&mut self, fight: &CompletedFight) {
        if !fight.killed || Self::is_addon_boss(fight.boss_object_type) {
            return;
        }
        if let Some(timer) = self.dungeon_timer.as_mut() {
            // Only credit deaths belonging to this run's instance.
            if fight.dungeon_entered_at == Some(timer.entered_at) {
                let death = timer
                    .boss_death
                    .map_or(fight.ended_at, |prev| prev.max(fight.ended_at));
                timer.boss_death = Some(death);
            }
        }
    }

    /// Close out the active dungeon run, adding its elapsed time to the running
    /// per-dungeon counter. Time is measured entry -> final boss death when a
    /// boss was killed, else entry -> `exit_time` (the player left / died).
    fn flush_dungeon_timer(&mut self, exit_time: i64) {
        let Some(timer) = self.dungeon_timer.take() else {
            return;
        };
        let end_ref = timer.boss_death.unwrap_or(exit_time);
        let elapsed = (end_ref - timer.entered_at).max(0);
        // Settle the Live Feed timer to the committed per-run value regardless of
        // whether the elapsed is large enough to record in the DB.
        self.pending_dungeon_freeze = Some((timer.map_seed, elapsed));
        if elapsed <= 0 {
            return;
        }
        let completed = timer.boss_death.is_some();
        if let Some(db) = self.database.as_mut() {
            if let Err(e) = db.add_dungeon_time(&timer.dungeon, elapsed, completed) {
                tracing::error!("[COMBAT] Failed to accumulate dungeon time: {}", e);
            }
        }
    }

    /// Whether a boss object type is an add-on (aux member such as a boss's
    /// minion, or a treasure crate) rather than a real boss. Add-ons never
    /// bound a run's time.
    fn is_addon_boss(boss_type: i32) -> bool {
        crate::assets::aux_target_for_type(boss_type).is_some()
            || crate::assets::is_treasure_crate_type(boss_type)
    }
}

#[cfg(test)]
mod tests {
    use super::super::types::{DamageProvenance, FightParticipant};
    use super::*;
    use crate::combat::ParticipantEndStatus;

    #[test]
    fn loot_completion_requires_all_persisted_kill_repairs() {
        let mut manager = CombatManager::new();
        assert!(!manager.loot_completion_repairs_complete().unwrap());
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("combat.db");
        manager.open_database_strict(&path, None).unwrap();
        assert!(!manager.loot_completion_repairs_complete().unwrap());
        let conn = rusqlite::Connection::open(path).unwrap();
        conn.execute_batch(
            "INSERT INTO historical_repairs(repair_id,cutoff,complete) VALUES
             ('curated-loot-completion-v1',0,1),
             ('asset-loot-completion-v1',0,1),
             ('ivory-completion-v1',0,0);",
        )
        .unwrap();
        assert!(!manager.loot_completion_repairs_complete().unwrap());
        conn.execute(
            "UPDATE historical_repairs SET complete=1 WHERE repair_id='ivory-completion-v1'",
            [],
        )
        .unwrap();
        assert!(manager.loot_completion_repairs_complete().unwrap());
        manager.close().unwrap();
        assert!(!manager.loot_completion_repairs_complete().unwrap());
    }

    fn fight(dungeon: &str, boss: &str, solo: bool) -> CompletedFight {
        let mut participants = vec![FightParticipant {
            object_id: 1,
            object_type: 0x0321,
            skin_id: 0,
            tex1: 0,
            tex2: 0,
            name: "You".to_string(),
            equipment: [0; 4],
            equipment_enchants: Default::default(),
            damage: 100,
            hits: 10,
            is_local: true,
            provenance: DamageProvenance::SelfComputed,
            end_status: super::super::types::ParticipantEndStatus::Present,
            pet: None,
            damage_taken: None,
            damage_taken_provenance: super::super::types::DamageTakenProvenance::Observed,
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
        }];
        if !solo {
            participants.push(FightParticipant {
                object_id: 2,
                object_type: 0x0321,
                skin_id: 0,
                tex1: 0,
                tex2: 0,
                name: "Ally".to_string(),
                equipment: [0; 4],
                equipment_enchants: Default::default(),
                damage: 200,
                hits: 20,
                is_local: false,
                provenance: DamageProvenance::Observed,
                end_status: super::super::types::ParticipantEndStatus::Present,
                pet: None,
                damage_taken: None,
                damage_taken_provenance: super::super::types::DamageTakenProvenance::Observed,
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
            });
        }
        CompletedFight {
            started_at: 0,
            ended_at: 1000,
            dungeon: dungeon.to_string(),
            dungeon_entered_at: None,
            dungeon_modifiers: Vec::new(),
            map_seed: 1,
            boss_object_type: 100,
            boss_name: boss.to_string(),
            boss_max_hp: 1000,
            boss_start_hp: 1000,
            local_object_id: 1,
            local_char_id: 7,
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
    fn disabled_group_is_not_recorded() {
        let mut m = CombatManager::new();
        let mut s = CombatHistorySettings::default();
        s.track_adept = false; // Undead Lair (3.5) is Adept.
        m.set_history_settings(s);
        assert!(!m.should_record(&fight("Undead Lair", "Septavius", false)));
        // Exaltation stays enabled.
        assert!(m.should_record(&fight("The Shatters", "The Forgotten King", false)));
    }

    #[test]
    fn the_live_overlay_follows_the_recording_settings() {
        let mut m = CombatManager::new();
        let mut s = CombatHistorySettings::default();
        s.track_adept = false;
        m.set_history_settings(s);
        let lair = fight("Undead Lair", "Septavius", false);
        assert!(!m.tracks_fight(
            &lair.dungeon,
            lair.boss_object_type,
            &lair.boss_name,
            &lair.participants
        ));
        let shatters = fight("The Shatters", "The Forgotten King", false);
        assert!(m.tracks_fight(
            &shatters.dungeon,
            shatters.boss_object_type,
            &shatters.boss_name,
            &shatters.participants
        ));
    }

    #[test]
    fn solo_gate_only_affects_solo_fights() {
        let mut m = CombatManager::new();
        let mut s = CombatHistorySettings::default();
        s.track_solo = false;
        m.set_history_settings(s);
        assert!(!m.should_record(&fight("The Shatters", "King", true)));
        assert!(m.should_record(&fight("The Shatters", "King", false)));
    }

    #[test]
    fn ungrouped_fight_is_always_recorded() {
        let mut m = CombatManager::new();
        // An unrated realm map with a boss that maps to no group is ungated even
        // when every group toggle is off.
        let s = CombatHistorySettings {
            track_exaltation: false,
            track_expert: false,
            track_adept: false,
            track_beginner: false,
            track_beacon_guardians: false,
            track_rookie_heroes: false,
            track_adept_heroes: false,
            track_veteran_heroes: false,
            track_adept_encounters: false,
            track_veteran_encounters: false,
            track_seasonal_encounters: false,
            track_treasure_crates: false,
            track_solo: true,
        };
        m.set_history_settings(s);
        assert!(m.should_record(&fight("Realm of the Mad God", "Realm Critter", false)));
    }

    fn killed_boss(dungeon: &str, entered_at: i64, ended_at: i64) -> CompletedFight {
        let mut f = fight(dungeon, "King", true);
        f.dungeon_entered_at = Some(entered_at);
        f.ended_at = ended_at;
        f.killed = true;
        f
    }

    #[test]
    fn mark_loot_completes_an_escaped_fight() {
        let assets = crate::assets::get_asset_manager();
        if let Some(dir) = crate::assets::find_assets_dir() {
            assets.set_assets_dir(&dir);
        }
        let _ = assets.try_load();
        let Some(mark) = assets.boss_mark_item_ids().into_iter().min() else {
            eprintln!("skipping: game assets not available");
            return;
        };
        let boss = crate::assets::LEGACY_LOD_IVORY_BOSS;
        let mut m = CombatManager::new();
        m.database = Some(super::super::database::CombatDatabase::open_in_memory().unwrap());
        // An escaped fight persisted for instance 42, then its Mark bag lands.
        let mut escaped = fight("Legacy Lair of Draconis", "Ivory Wyvern", false);
        escaped.map_seed = 42;
        escaped.boss_object_type = boss;
        escaped.killed = false;
        escaped.reached_zero = false;
        escaped.started_at = 1_000;
        escaped.ended_at = 61_000;
        m.persist(vec![escaped]);
        assert!(
            !m.database
                .as_ref()
                .unwrap()
                .recent_fights(10)
                .unwrap()
                .is_empty(),
            "the escaped fight is recorded"
        );

        m.on_boss_loot(boss, 42, 65_000, &[mark]);

        let fights = m.database.as_ref().unwrap().recent_fights(10).unwrap();
        assert_eq!(fights.len(), 1);
        assert!(
            fights[0].killed,
            "the Mark bag completes the escaped fight it proves was killed"
        );
        // A completion records no new fight, so a fight-count poll cannot see it:
        // the manager queues the changed card for the UI and reports it once.
        assert_eq!(
            m.take_pending_history_changes(),
            vec![FightSelection::Single(fights[0].id)],
            "the completed card is queued for the Combat History view"
        );
        assert!(
            m.take_pending_history_changes().is_empty(),
            "the change is only reported once"
        );
    }

    /// The live ordering that used to lose Ice Citadel's main boss: the Mark bag
    /// lands while Esben's fight is still open, so there is nothing to complete
    /// yet; the escaped row is persisted at the next map change and the buffered
    /// proof must finish it then.
    #[test]
    fn a_buffered_mark_bag_completes_the_main_boss_persisted_later() {
        const ESBEN: i32 = 40_166;
        let assets = crate::assets::get_asset_manager();
        if let Some(dir) = crate::assets::find_assets_dir() {
            assets.set_assets_dir(&dir);
        }
        let _ = assets.try_load();
        let Some(mark) = assets.object_id_for_display_name("Mark of Esben") else {
            eprintln!("skipping: game assets not available");
            return;
        };
        if !assets.boss_mark_item_ids().contains(&mark) {
            eprintln!("skipping: Mark of Esben is not indexed");
            return;
        }
        let mut m = CombatManager::new();
        m.database = Some(super::super::database::CombatDatabase::open_in_memory().unwrap());

        // The bag proves the kill while the fight is still open: no row yet.
        m.on_boss_loot(ESBEN, 42, 55_000, &[mark]);
        assert!(
            m.database
                .as_ref()
                .unwrap()
                .recent_fights(10)
                .unwrap()
                .is_empty(),
            "the open fight has not been persisted"
        );

        // The map change finalizes the fight as Escaped and persists it.
        let mut esben = fight("Ice Citadel", "Esben the Neurotic", false);
        esben.map_seed = 42;
        esben.boss_object_type = ESBEN;
        esben.killed = false;
        esben.reached_zero = false;
        esben.started_at = 1_000;
        esben.ended_at = 61_000;
        esben.encounter_id = Some("ice_citadel".to_string());
        esben.encounter_run_id = Some("ic-run".to_string());
        m.persist(vec![esben]);

        let fights = m.database.as_ref().unwrap().recent_fights(10).unwrap();
        assert_eq!(fights.len(), 1);
        assert!(
            fights[0].killed,
            "the buffered Mark bag completes the escaped main boss"
        );
    }

    /// The Head of Shaitan drops no Mark, so its guaranteed bag is what completes
    /// the fight the local player left before the killing blow.
    #[test]
    fn bag_loot_completes_a_markless_boss_fight() {
        const HEAD: i32 = 28058;
        let mut m = CombatManager::new();
        m.database = Some(super::super::database::CombatDatabase::open_in_memory().unwrap());
        let mut escaped = fight("Lair of Shaitan", "Shaitan the Advisor", false);
        escaped.map_seed = 42;
        escaped.boss_object_type = HEAD;
        escaped.killed = false;
        escaped.reached_zero = false;
        escaped.started_at = 1_000;
        escaped.ended_at = 61_000;
        m.persist(vec![escaped]);

        // The bag lands 25 s after the fight closed, carrying an ordinary drop.
        m.on_boss_loot(HEAD, 42, 86_000, &[17]);

        let fights = m.database.as_ref().unwrap().recent_fights(10).unwrap();
        assert_eq!(fights.len(), 1);
        assert!(
            fights[0].killed,
            "the Head's bag completes the escaped fight it proves was killed"
        );
        // A bag with no instance (Nexus) proves nothing.
        let mut nexus_escaped = fight("Lair of Shaitan", "Shaitan the Advisor", false);
        nexus_escaped.map_seed = 0;
        nexus_escaped.boss_object_type = HEAD;
        nexus_escaped.killed = false;
        nexus_escaped.reached_zero = false;
        m.persist(vec![nexus_escaped]);
        m.on_boss_loot(HEAD, 0, 90_000, &[17]);
        assert!(
            m.database
                .as_ref()
                .unwrap()
                .recent_fights(10)
                .unwrap()
                .iter()
                .filter(|f| f.map_seed == 0)
                .all(|f| !f.killed),
            "a bag outside an instance completes nothing"
        );
    }

    /// A bag attributed to the boss itself proves the kill even when it holds no
    /// Mark: the fight of a boss killed out of sight is suspended as a despawn and
    /// stored Escaped, so the bag is the only evidence it ever died.
    #[test]
    fn a_boss_bag_without_a_mark_completes_its_escaped_fight() {
        const CWF: i32 = 22_138;
        let assets = crate::assets::get_asset_manager();
        if let Some(dir) = crate::assets::find_assets_dir() {
            assets.set_assets_dir(&dir);
        }
        let _ = assets.try_load();
        if !assets.bag_attribution_proves_kill(CWF) {
            eprintln!("skipping: game assets not available");
            return;
        }
        let mut m = CombatManager::new();
        m.database = Some(super::super::database::CombatDatabase::open_in_memory().unwrap());
        let mut escaped = fight("Realm", "Crystal Worm Father", false);
        escaped.map_seed = 42;
        escaped.boss_object_type = CWF;
        escaped.killed = false;
        escaped.reached_zero = false;
        escaped.started_at = 1_000;
        escaped.ended_at = 61_000;
        m.persist(vec![escaped]);

        // The bag lands with an ordinary potion in it: nothing here is a Mark.
        m.on_boss_loot(CWF, 42, 65_000, &[2_593]);

        let fights = m.database.as_ref().unwrap().recent_fights(10).unwrap();
        assert_eq!(fights.len(), 1);
        assert!(
            fights[0].killed,
            "a bag attributed to the boss completes the fight it proves was killed"
        );
    }

    /// A death broadcast that arrives after the fight containing the death was
    /// written must still land on the stored participant: a burst of deaths at the
    /// end of a clear is announced up to a few hundred ms after a concurrent phase
    /// was already persisted, which used to leave those deaths recorded as nexuses.
    #[test]
    fn a_late_death_broadcast_repairs_the_stored_fight() {
        let mut m = CombatManager::new();
        m.database = Some(super::super::database::CombatDatabase::open_in_memory().unwrap());
        let mut f = fight("Oryx's Sanctuary", "Oryx the Mad God", false);
        f.map_seed = 42;
        f.started_at = 1_000_000;
        f.ended_at = 1_060_000;
        for p in &mut f.participants {
            if !p.is_local {
                p.end_status = ParticipantEndStatus::Nexused;
            }
        }
        m.persist(vec![f]);
        let id = m.database.as_ref().unwrap().recent_fights(1).unwrap()[0].id;

        // The broadcast for a death inside the fight's window lands afterwards.
        m.on_remote_death("Ally", "Oryx the Mad God", 1837, 1_030_000);
        m.on_tick(1_040_000);

        let record = m
            .database
            .as_ref()
            .unwrap()
            .fight_detail(id)
            .unwrap()
            .unwrap();
        let ally = record
            .participants
            .iter()
            .find(|p| p.name == "Ally")
            .unwrap();
        assert_eq!(
            ally.end_status,
            ParticipantEndStatus::Died { grave_type: 1837 },
            "the stored row is corrected from the broadcast's exact grave"
        );
    }

    /// A transient write failure must not lose a buffered kill proof: it stays
    /// queued and the next lifecycle retries it.
    #[test]
    fn a_failed_kill_proof_stays_buffered_until_it_applies() {
        const HEAD: i32 = 28058;
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("combat_history.db");
        // The writer records an escaped Head fight and stays open, so the manager
        // can then be pointed at a read-only connection whose writes fail.
        let mut writer = super::super::database::CombatDatabase::open_writer(&path).unwrap();
        let mut escaped = fight("Lair of Shaitan", "Shaitan the Advisor", false);
        escaped.map_seed = 42;
        escaped.boss_object_type = HEAD;
        escaped.killed = false;
        escaped.reached_zero = false;
        escaped.started_at = 1_000;
        escaped.ended_at = 61_000;
        writer.insert_fight(&escaped).unwrap();

        let mut m = CombatManager::new();
        m.database = Some(super::super::database::CombatDatabase::open_reader_at(&path).unwrap());

        // The reader sees the escaped fight, and its write really fails: the kept
        // proof can only be the failed update, never an unfound row.
        assert_eq!(
            m.database
                .as_ref()
                .unwrap()
                .recent_fights(10)
                .unwrap()
                .len(),
            1,
            "the readonly reader sees the fight it has to fail to complete"
        );
        assert!(
            m.database
                .as_mut()
                .unwrap()
                .mark_boss_killed_by_loot(42, HEAD, 86_000)
                .is_err(),
            "the readonly connection cannot record the kill"
        );

        // The bag proves the kill, but the readonly connection cannot record it.
        m.on_boss_loot(HEAD, 42, 86_000, &[17]);

        assert_eq!(
            m.pending_kill_proofs.len(),
            1,
            "a failed write keeps its proof for the next attempt"
        );
        assert!(
            m.take_pending_history_changes().is_empty(),
            "a failed write reports nothing to the UI"
        );

        // The next map change retries it, and the fight completes.
        m.database = Some(writer);
        m.on_map_change("Nexus", 0, 90_000, &[]);

        let fights = m.database.as_ref().unwrap().recent_fights(10).unwrap();
        assert_eq!(fights.len(), 1);
        assert!(fights[0].killed, "the retry completes the abandoned fight");
        assert_eq!(
            m.take_pending_history_changes(),
            vec![FightSelection::Single(fights[0].id)],
            "the completion is only reported once it actually applies"
        );
    }

    #[test]
    fn dungeon_timer_counts_entry_to_boss_death_on_completion() {
        let mut m = CombatManager::new();
        m.database = Some(super::super::database::CombatDatabase::open_in_memory().unwrap());
        m.on_map_change("The Shatters", 42, 1_000, &[]);
        m.persist(vec![killed_boss("The Shatters", 1_000, 5_000)]);
        // Player lingers, then leaves: post-kill time is not counted.
        m.on_map_change("Nexus", 0, 9_000, &[]);

        let totals = m.database.as_ref().unwrap().dungeon_time_totals().unwrap();
        assert_eq!(totals.len(), 1);
        assert_eq!(totals[0].dungeon, "The Shatters");
        assert_eq!(totals[0].total_time_ms, 4_000);
        assert_eq!(totals[0].completions, 1);
    }

    #[test]
    fn dungeon_timer_counts_entry_to_exit_when_boss_not_killed() {
        let mut m = CombatManager::new();
        m.database = Some(super::super::database::CombatDatabase::open_in_memory().unwrap());
        m.on_map_change("The Nest", 7, 1_000, &[]);
        // No boss kill; player disconnects mid-run.
        m.on_disconnect(4_000);

        let totals = m.database.as_ref().unwrap().dungeon_time_totals().unwrap();
        assert_eq!(totals.len(), 1);
        assert_eq!(totals[0].dungeon, "The Nest");
        assert_eq!(totals[0].total_time_ms, 3_000);
        assert_eq!(totals[0].completions, 0);
    }

    #[test]
    fn dungeon_timer_ignores_realm_and_hubs() {
        let mut m = CombatManager::new();
        m.database = Some(super::super::database::CombatDatabase::open_in_memory().unwrap());
        m.on_map_change("{s.rotmg}", 1, 1_000, &[]); // normalizes to Realm
        m.on_map_change("Nexus", 0, 9_000, &[]);
        assert!(m
            .database
            .as_ref()
            .unwrap()
            .dungeon_time_totals()
            .unwrap()
            .is_empty());
    }

    #[test]
    fn dungeon_timer_flushes_on_local_death_before_boss_kill() {
        let mut m = CombatManager::new();
        m.database = Some(super::super::database::CombatDatabase::open_in_memory().unwrap());
        m.on_map_change("The Shatters", 42, 1_000, &[]);
        // Player dies at t=3000 without killing the boss; later nexus is a no-op.
        m.on_local_death(7, 0, 3_000);
        m.on_map_change("Nexus", 0, 20_000, &[]);

        let totals = m.database.as_ref().unwrap().dungeon_time_totals().unwrap();
        assert_eq!(totals.len(), 1);
        assert_eq!(totals[0].dungeon, "The Shatters");
        assert_eq!(totals[0].total_time_ms, 2_000);
        assert_eq!(totals[0].completions, 0);
    }

    #[test]
    fn flush_records_dungeon_freeze_with_seed_and_committed_elapsed() {
        let mut m = CombatManager::new();
        m.database = Some(super::super::database::CombatDatabase::open_in_memory().unwrap());
        m.on_map_change("The Shatters", 42, 1_000, &[]);
        m.persist(vec![killed_boss("The Shatters", 1_000, 5_000)]);
        // No freeze until the run ends.
        assert_eq!(m.take_dungeon_freeze(), None);
        // Leaving to the nexus flushes: freeze carries the seed and the committed
        // entry -> boss-death elapsed (post-kill lingering excluded).
        m.on_map_change("Nexus", 0, 9_000, &[]);
        assert_eq!(m.take_dungeon_freeze(), Some((42, 4_000)));
        // Drained once.
        assert_eq!(m.take_dungeon_freeze(), None);
    }
}
