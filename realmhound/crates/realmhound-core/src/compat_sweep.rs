//! All-account paired historical repair sweep and Epoch 1 stamping for bridge
//! release `vB`.
//!
//! Enumerates every registered account in [`AccountRegistryStore`], acquires
//! each account's [`ProfileLock`], opens its combat and loot databases as a
//! pair via [`LootDatabase::open_writer_at_combat_cutoff`], drives all
//! historical repairs to completion (or terminal abandonment for poison rows),
//! stamps `rh_meta.compat_epoch`, runs `PRAGMA wal_checkpoint(TRUNCATE)`, and
//! once the full stamping predicate passes persists `settings.compat_epoch`
//! and atomically writes `compat.json` last.

use std::io;
use std::sync::mpsc::Sender;
use std::sync::Arc;
use std::time::Duration;

use crate::account::migration::FlatLayoutMigration;
use crate::account::{
    AccountKey, AccountPaths, AccountPersistencePaths, AccountRegistryStore, CredentialStore,
    ProfileLock,
};
use crate::combat::CombatDatabase;
use crate::compat::{self, CompatMarker, PendingSummary, CURRENT_EPOCH};
use crate::loot::LootDatabase;
use crate::maintenance::MaintenanceLog;
use crate::settings::{Settings, SETTINGS_VERSION};
use crate::storage::StorageRoot;

/// Execution pacing for [`run_all_account_sweep`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SweepMode {
    /// Background mode: sleeps `batch_delay` between repair batches.
    Background { batch_delay: Duration },
    /// Foreground "Finish now" mode: runs unthrottled to completion.
    Foreground,
}

/// Progress snapshot emitted during [`run_all_account_sweep`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SweepProgress {
    pub accounts_done: usize,
    pub accounts_total: usize,
    pub pending_repairs: usize,
    pub percent: u8,
}

/// Result of running [`run_all_account_sweep`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SweepOutcome {
    /// Installation was already stamped at `CURRENT_EPOCH`.
    AlreadyStamped,
    /// Full stamping predicate passed; all DBs, `settings.json`, and
    /// `compat.json` are stamped at `CURRENT_EPOCH`.
    Stamped {
        accounts_swept: usize,
        abandoned_repairs: usize,
    },
    /// Sweep could not finish yet (prerequisite unmet, assets not loaded,
    /// profile locked, or I/O error). Safe to retry.
    Incomplete {
        reason: String,
        pending_repairs: usize,
    },
}

/// Configuration for [`run_all_account_sweep`].
pub struct SweepConfig {
    pub mode: SweepMode,
    pub stamped_by: String,
    /// Account currently held open by the live process (checked read-only so
    /// the sweep does not contend on its own [`ProfileLock`]).
    pub active_account: Option<AccountKey>,
    pub progress_tx: Option<Sender<SweepProgress>>,
}

impl Default for SweepConfig {
    fn default() -> Self {
        Self {
            mode: SweepMode::Foreground,
            stamped_by: env!("CARGO_PKG_VERSION").to_string(),
            active_account: None,
            progress_tx: None,
        }
    }
}

/// Run the full Epoch 1 stamping sweep across all registered accounts.
pub fn run_all_account_sweep(
    local: &StorageRoot,
    roaming: Option<&StorageRoot>,
    credentials: Arc<dyn CredentialStore>,
    config: SweepConfig,
) -> SweepOutcome {
    let settings_path = match local.ensure_no_links("settings.json") {
        Ok(path) => path,
        Err(err) => {
            return SweepOutcome::Incomplete {
                reason: format!("invalid settings path: {err}"),
                pending_repairs: 0,
            };
        }
    };
    let settings = match Settings::load_explicit(&settings_path) {
        Ok(settings) => settings,
        Err(err) => {
            return SweepOutcome::Incomplete {
                reason: format!("settings could not be loaded: {err}"),
                pending_repairs: 0,
            };
        }
    };

    if compat::read_local_epoch(local) >= CURRENT_EPOCH && settings.compat_epoch >= CURRENT_EPOCH {
        return SweepOutcome::AlreadyStamped;
    }

    // Prerequisite 1: no pending flat-layout migration.
    if FlatLayoutMigration::new(local.clone(), roaming.cloned(), credentials.clone())
        .has_pending_flat_sources()
    {
        return SweepOutcome::Incomplete {
            reason: "flat-layout migration is still pending".to_string(),
            pending_repairs: 0,
        };
    }

    // Prerequisite 2: settings at target version.
    if settings.version < SETTINGS_VERSION {
        return SweepOutcome::Incomplete {
            reason: format!(
                "settings version {} is below required {}",
                settings.version, SETTINGS_VERSION
            ),
            pending_repairs: 0,
        };
    }

    // Prerequisite 3: Windows legacy credentials purged or not found.
    if let Err(err) = credentials.purge_accounts() {
        return SweepOutcome::Incomplete {
            reason: format!("legacy credential purge failed: {err}"),
            pending_repairs: 0,
        };
    }
    for filename in ["access_token.txt", "access_token.txt.tmp"] {
        match local.ensure_no_links(filename) {
            Ok(path) => match std::fs::remove_file(path) {
                Ok(()) => {}
                Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                Err(err) => {
                    return SweepOutcome::Incomplete {
                        reason: format!("could not remove legacy {filename}: {err}"),
                        pending_repairs: 0,
                    };
                }
            },
            Err(err) => {
                return SweepOutcome::Incomplete {
                    reason: format!("invalid legacy token path {filename}: {err}"),
                    pending_repairs: 0,
                };
            }
        }
    }

    // Prerequisite 4: enumerate all registered accounts and sweep/verify DBs.
    let registry_store = AccountRegistryStore::new(local.clone());
    let reconciled = match registry_store.reconcile() {
        Ok(reconciled) => reconciled,
        Err(err) => {
            return SweepOutcome::Incomplete {
                reason: format!("account registry reconciliation failed: {err}"),
                pending_repairs: 0,
            };
        }
    };

    let accounts: Vec<AccountKey> = reconciled
        .registry
        .accounts()
        .iter()
        .map(|entry| entry.key())
        .collect();
    let total_accounts = accounts.len();
    let mut accounts_done = 0usize;
    let mut abandoned_total = 0usize;

    emit_progress(&config.progress_tx, 0, total_accounts, 0);

    for key in accounts {
        if config.active_account == Some(key) {
            match verify_active_account_stamped(local, key) {
                Ok(abandoned) => {
                    abandoned_total += abandoned;
                }
                Err((reason, pending_repairs)) => {
                    return SweepOutcome::Incomplete {
                        reason,
                        pending_repairs,
                    };
                }
            }
        } else {
            match sweep_single_account(
                local,
                key,
                config.mode,
                accounts_done,
                total_accounts,
                &config.progress_tx,
            ) {
                Ok(abandoned) => {
                    abandoned_total += abandoned;
                }
                Err((reason, pending_repairs)) => {
                    return SweepOutcome::Incomplete {
                        reason,
                        pending_repairs,
                    };
                }
            }
        }
        accounts_done += 1;
        emit_progress(&config.progress_tx, accounts_done, total_accounts, 0);
    }

    // All prerequisites passed: reload settings fresh to avoid clobbering
    // concurrent UI changes, persist settings.compat_epoch, then compat.json LAST.
    let mut fresh_settings = match Settings::load_explicit(&settings_path) {
        Ok(settings) => settings,
        Err(err) => {
            return SweepOutcome::Incomplete {
                reason: format!("failed to reload settings before stamping: {err}"),
                pending_repairs: 0,
            };
        }
    };
    fresh_settings.version = SETTINGS_VERSION;
    fresh_settings.compat_epoch = fresh_settings.compat_epoch.max(CURRENT_EPOCH);
    if let Err(err) = fresh_settings.save_to_root(local) {
        return SweepOutcome::Incomplete {
            reason: format!("failed to persist settings compat_epoch: {err}"),
            pending_repairs: 0,
        };
    }

    let marker = CompatMarker {
        epoch: CURRENT_EPOCH,
        stamped_by: config.stamped_by,
    };
    if let Err(err) = compat::write_marker(local, &marker) {
        return SweepOutcome::Incomplete {
            reason: format!("failed to write compat.json: {err}"),
            pending_repairs: 0,
        };
    }

    SweepOutcome::Stamped {
        accounts_swept: total_accounts,
        abandoned_repairs: abandoned_total,
    }
}

fn verify_active_account_stamped(
    local: &StorageRoot,
    key: AccountKey,
) -> Result<usize, (String, usize)> {
    let paths = AccountPaths::new(local.clone(), key);
    let persistence = AccountPersistencePaths::for_profile(&paths)
        .map_err(|err| (format!("profile paths invalid for {key}: {err}"), 0))?;
    let combat_path = persistence.combat_database();
    let loot_path = persistence.loot_database();
    let mut abandoned = 0usize;

    if combat_path.exists() {
        let combat = CombatDatabase::open_reader_at(&combat_path).map_err(|err| {
            (
                format!("failed to read active combat DB for {key}: {err}"),
                0,
            )
        })?;
        let pending = combat.pending_work().map_err(|err| {
            (
                format!("failed to query active combat pending work: {err}"),
                0,
            )
        })?;
        abandoned += pending.abandoned_repairs;
        let epoch = combat
            .read_compat_epoch()
            .map_err(|err| (format!("failed to read active combat epoch: {err}"), 0))?;
        if !pending.is_complete() || epoch < CURRENT_EPOCH {
            return Err((
                format!("active account {key} combat DB not yet stamped"),
                pending.pending_repairs,
            ));
        }
    }

    if loot_path.exists() {
        let loot = LootDatabase::open_reader_at(&loot_path)
            .map_err(|err| (format!("failed to read active loot DB for {key}: {err}"), 0))?;
        let pending = loot.pending_work().map_err(|err| {
            (
                format!("failed to query active loot pending work: {err}"),
                0,
            )
        })?;
        abandoned += pending.abandoned_repairs;
        let epoch = loot
            .read_compat_epoch()
            .map_err(|err| (format!("failed to read active loot epoch: {err}"), 0))?;
        if !pending.is_complete() || epoch < CURRENT_EPOCH {
            return Err((
                format!("active account {key} loot DB not yet stamped"),
                pending.pending_repairs,
            ));
        }
    }

    Ok(abandoned)
}

fn sweep_single_account(
    local: &StorageRoot,
    key: AccountKey,
    mode: SweepMode,
    accounts_done: usize,
    accounts_total: usize,
    progress_tx: &Option<Sender<SweepProgress>>,
) -> Result<usize, (String, usize)> {
    let _lock = ProfileLock::acquire(local, key)
        .map_err(|err| (format!("could not lock profile {key}: {err}"), 0))?;

    let paths = AccountPaths::new(local.clone(), key);
    let persistence = AccountPersistencePaths::for_profile(&paths)
        .map_err(|err| (format!("profile paths invalid for {key}: {err}"), 0))?;
    let combat_path = persistence.combat_database();
    let loot_path = persistence.loot_database();

    let combat_exists = combat_path.exists();
    let loot_exists = loot_path.exists();
    if !combat_exists && !loot_exists {
        return Ok(0);
    }

    let mut combat_db = if combat_exists {
        Some(
            CombatDatabase::open_writer_with_loot(combat_path, loot_exists.then_some(loot_path))
                .map_err(|err| (format!("failed to open combat DB for {key}: {err}"), 0))?,
        )
    } else {
        None
    };

    let combat_cutoff = combat_db
        .as_ref()
        .and_then(|db| db.historical_fight_cutoff().ok());

    let mut loot_db = if loot_exists {
        Some(
            LootDatabase::open_writer_at_combat_cutoff(
                loot_path,
                combat_exists.then_some(combat_path),
                combat_cutoff,
            )
            .map_err(|err| (format!("failed to open loot DB for {key}: {err}"), 0))?,
        )
    } else {
        None
    };

    let mut combat_log = MaintenanceLog::default();
    let mut loot_log = MaintenanceLog::default();
    let mut combat_seeded = combat_db.is_none();
    let mut stall_rounds = 0u32;

    loop {
        let before_combat = combat_db
            .as_ref()
            .map(|db| db.pending_work())
            .transpose()
            .map_err(|err| (format!("combat pending_work failed for {key}: {err}"), 0))?
            .unwrap_or_default();
        let before_loot = loot_db
            .as_ref()
            .map(|db| db.pending_work())
            .transpose()
            .map_err(|err| (format!("loot pending_work failed for {key}: {err}"), 0))?
            .unwrap_or_default();

        let before_combat_fp = combat_db
            .as_ref()
            .map(|db| db.repair_progress_fingerprint())
            .transpose()
            .map_err(|err| (format!("combat fingerprint failed for {key}: {err}"), 0))?;
        let before_loot_fp = loot_db
            .as_ref()
            .map(|db| db.repair_progress_fingerprint())
            .transpose()
            .map_err(|err| (format!("loot fingerprint failed for {key}: {err}"), 0))?;

        let total_pending = before_combat.pending_repairs + before_loot.pending_repairs;
        emit_progress(progress_tx, accounts_done, accounts_total, total_pending);

        if combat_seeded && total_pending == 0 {
            break;
        }

        let mut made_step = false;

        // Run loot batch only after legacy combat repairs finish and unless loot
        // is waiting on combat's loot-completion repairs (matching processor.rs).
        let combat_has_legacy = combat_db
            .as_ref()
            .is_some_and(|c| c.has_legacy_repairs().unwrap_or(false));
        if let Some(loot) = loot_db.as_mut() {
            let loot_waiting_on_combat = loot.awaits_combat_completion().unwrap_or(false)
                && combat_db
                    .as_ref()
                    .is_some_and(|c| !c.loot_completion_repairs_complete().unwrap_or(false));
            if !combat_has_legacy && !loot_waiting_on_combat && !before_loot.is_complete() {
                match loot.historical_repair_batch_logged(&mut loot_log) {
                    Ok((changed, _pending)) => {
                        made_step |= changed;
                    }
                    Err(err) => {
                        tracing::warn!(
                            account = %key,
                            error = %err,
                            "[COMPAT] Loot repair batch failed during sweep; retry tracked"
                        );
                    }
                }
            }
        }

        // Run combat batch (at least once to seed/complete recurring jobs).
        if let Some(combat) = combat_db.as_mut() {
            if !combat_seeded || !before_combat.is_complete() {
                match combat.historical_repair_batch_logged(
                    loot_exists.then_some(loot_path),
                    &mut combat_log,
                ) {
                    Ok(batch) => {
                        combat_seeded = true;
                        made_step |= batch.history_changed;
                    }
                    Err(err) => {
                        combat_seeded = true;
                        tracing::warn!(
                            account = %key,
                            error = %err,
                            "[COMPAT] Combat repair batch failed during sweep; retry tracked"
                        );
                    }
                }
            }
        }

        let after_combat = combat_db
            .as_ref()
            .map(|db| db.pending_work())
            .transpose()
            .map_err(|err| (format!("combat pending_work failed for {key}: {err}"), 0))?
            .unwrap_or_default();
        let after_loot = loot_db
            .as_ref()
            .map(|db| db.pending_work())
            .transpose()
            .map_err(|err| (format!("loot pending_work failed for {key}: {err}"), 0))?
            .unwrap_or_default();
        let after_combat_fp = combat_db
            .as_ref()
            .map(|db| db.repair_progress_fingerprint())
            .transpose()
            .map_err(|err| (format!("combat fingerprint failed for {key}: {err}"), 0))?;
        let after_loot_fp = loot_db
            .as_ref()
            .map(|db| db.repair_progress_fingerprint())
            .transpose()
            .map_err(|err| (format!("loot fingerprint failed for {key}: {err}"), 0))?;

        let after_pending = after_combat.pending_repairs + after_loot.pending_repairs;
        if combat_seeded && after_pending == 0 {
            break;
        }

        let made_progress = after_combat != before_combat
            || after_loot != before_loot
            || after_combat_fp != before_combat_fp
            || after_loot_fp != before_loot_fp
            || made_step;
        if !made_progress {
            stall_rounds += 1;
            if stall_rounds >= 3 {
                return Err((
                    format!(
                        "repairs made no progress for account {key} (assets unloaded or persistent DB error)"
                    ),
                    after_pending,
                ));
            }
        } else {
            stall_rounds = 0;
        }

        if let SweepMode::Background { batch_delay } = mode {
            if !batch_delay.is_zero() {
                std::thread::sleep(batch_delay);
            }
        }
    }

    let mut abandoned = 0usize;
    if let Some(mut combat) = combat_db {
        let summary: PendingSummary = combat
            .pending_work()
            .map_err(|err| (format!("combat pending_work failed for {key}: {err}"), 0))?;
        abandoned += summary.abandoned_repairs;
        combat
            .stamp_compat_epoch(CURRENT_EPOCH)
            .map_err(|err| (format!("failed to stamp combat DB for {key}: {err}"), 0))?;
        combat
            .close()
            .map_err(|err| (format!("failed to close combat DB for {key}: {err}"), 0))?;
    }

    if let Some(mut loot) = loot_db {
        let summary: PendingSummary = loot
            .pending_work()
            .map_err(|err| (format!("loot pending_work failed for {key}: {err}"), 0))?;
        abandoned += summary.abandoned_repairs;
        loot.stamp_compat_epoch(CURRENT_EPOCH)
            .map_err(|err| (format!("failed to stamp loot DB for {key}: {err}"), 0))?;
        loot.close()
            .map_err(|err| (format!("failed to close loot DB for {key}: {err}"), 0))?;
    }

    Ok(abandoned)
}

fn emit_progress(
    tx: &Option<Sender<SweepProgress>>,
    accounts_done: usize,
    accounts_total: usize,
    pending_repairs: usize,
) {
    let Some(tx) = tx else {
        return;
    };
    let percent = if accounts_total == 0 {
        100
    } else {
        ((accounts_done * 100) / accounts_total).min(100) as u8
    };
    let _ = tx.send(SweepProgress {
        accounts_done,
        accounts_total,
        pending_repairs,
        percent,
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::account::{AccountId, InMemoryCredentialStore};
    use chrono::Utc;
    use tempfile::TempDir;

    struct TestAssetsGuard {
        _dir: TempDir,
        previous_dir: Option<std::path::PathBuf>,
    }

    impl TestAssetsGuard {
        fn load_if_needed() -> Option<Self> {
            let manager = crate::assets::get_asset_manager();
            if manager.is_loaded() {
                return None;
            }
            let dir = TempDir::new().unwrap();
            let previous_dir = manager.assets_dir();
            std::fs::write(
                dir.path().join("ObjectID.list"),
                "100;The Forgotten King;Character;;;;ENEMY,BOSS;The Forgotten King\n",
            )
            .unwrap();
            manager.set_assets_dir(dir.path());
            assert!(manager.try_load());
            Some(Self {
                _dir: dir,
                previous_dir,
            })
        }
    }

    impl Drop for TestAssetsGuard {
        fn drop(&mut self) {
            crate::assets::get_asset_manager().set_assets_dir(
                self.previous_dir
                    .clone()
                    .unwrap_or_else(|| self._dir.path().join("unloaded")),
            );
        }
    }

    #[test]
    fn layer2_rejects_unstamped_db_and_accepts_stamped_db() {
        let dir = TempDir::new().unwrap();
        let combat_path = dir.path().join("combat_history.db");
        let loot_path = dir.path().join("loot_history.db");

        {
            let combat = CombatDatabase::open_writer(&combat_path).unwrap();
            let loot = LootDatabase::open_writer(&loot_path, Some(&combat_path)).unwrap();
            assert_eq!(combat.read_compat_epoch().unwrap(), 0);
            assert_eq!(loot.read_compat_epoch().unwrap(), 0);
            // Unstamped DBs fail Layer 2 when min_supported_epoch = 1.
            drop(combat);
            drop(loot);
        }

        assert!(matches!(
            CombatDatabase::open_writer_checked(&combat_path, None, 1),
            Err(compat::CompatDbError::NeedsBridge { found_epoch: 0, .. })
        ));
        assert!(matches!(
            LootDatabase::open_writer_at_combat_cutoff_checked(&loot_path, None, None, 1),
            Err(compat::CompatDbError::NeedsBridge { found_epoch: 0, .. })
        ));

        // Stamp both DBs to Epoch 1.
        {
            let mut combat = CombatDatabase::open_writer(&combat_path).unwrap();
            combat.stamp_compat_epoch(CURRENT_EPOCH).unwrap();
            combat.close().unwrap();
            let mut loot = LootDatabase::open_writer(&loot_path, Some(&combat_path)).unwrap();
            loot.stamp_compat_epoch(CURRENT_EPOCH).unwrap();
            loot.close().unwrap();
        }

        // Now Layer 2 accepts both at min_supported_epoch = 1.
        let combat = CombatDatabase::open_writer_checked(&combat_path, None, 1).unwrap();
        assert_eq!(combat.read_compat_epoch().unwrap(), CURRENT_EPOCH);
        let loot =
            LootDatabase::open_writer_at_combat_cutoff_checked(&loot_path, None, None, 1).unwrap();
        assert_eq!(loot.read_compat_epoch().unwrap(), CURRENT_EPOCH);
    }

    #[test]
    fn poison_row_is_abandoned_after_retry_cap_and_sweep_stamps_all_accounts() {
        let _assets = TestAssetsGuard::load_if_needed();
        let dir = TempDir::new().unwrap();
        let local = StorageRoot::from_path(dir.path()).unwrap();
        let creds = Arc::new(InMemoryCredentialStore::default());
        let store = AccountRegistryStore::new(local.clone());

        // Register two accounts, seed DBs on both, and inject a poison row on account 2.
        let a1 = store
            .register_verified(AccountId::new("ACC_ONE").unwrap(), Some("One"), Utc::now())
            .unwrap();
        let a2 = store
            .register_verified(AccountId::new("ACC_TWO").unwrap(), Some("Two"), Utc::now())
            .unwrap();

        for key in [a1.key(), a2.key()] {
            let paths = AccountPaths::new(local.clone(), key);
            let persistence = AccountPersistencePaths::for_profile(&paths).unwrap();
            let combat = CombatDatabase::open_writer(&persistence.combat_database()).unwrap();
            let loot = LootDatabase::open_writer(
                &persistence.loot_database(),
                Some(&persistence.combat_database()),
            )
            .unwrap();
            combat.close().unwrap();
            loot.close().unwrap();
        }

        // Inject an unrecognized poison repair row into account 2's loot DB.
        let p2 = AccountPersistencePaths::for_profile(&AccountPaths::new(local.clone(), a2.key()))
            .unwrap();
        {
            let conn = rusqlite::Connection::open(p2.loot_database()).unwrap();
            conn.execute(
                "INSERT INTO legacy_loot_repairs (repair_id, ordinal, cutoff, complete)
                 VALUES ('poison-unknown-repair', 0, 10, 0)",
                [],
            )
            .unwrap();
        }

        let outcome = run_all_account_sweep(
            &local,
            None,
            creds,
            SweepConfig {
                mode: SweepMode::Foreground,
                stamped_by: "0.23.0-test".to_string(),
                active_account: None,
                progress_tx: None,
            },
        );
        assert_eq!(
            outcome,
            SweepOutcome::Stamped {
                accounts_swept: 2,
                abandoned_repairs: 1,
            }
        );

        // Verify all three stamps: rh_meta, settings.json, compat.json.
        assert_eq!(compat::read_local_epoch(&local), CURRENT_EPOCH);
        let settings = Settings::load_explicit(&dir.path().join("settings.json")).unwrap();
        assert_eq!(settings.compat_epoch, CURRENT_EPOCH);
        for key in [a1.key(), a2.key()] {
            let paths = AccountPaths::new(local.clone(), key);
            let persistence = AccountPersistencePaths::for_profile(&paths).unwrap();
            let c = CombatDatabase::open_reader_at(&persistence.combat_database()).unwrap();
            assert_eq!(c.read_compat_epoch().unwrap(), CURRENT_EPOCH);
            assert!(c.pending_work().unwrap().is_complete());
            let l = LootDatabase::open_reader_at(&persistence.loot_database()).unwrap();
            assert_eq!(l.read_compat_epoch().unwrap(), CURRENT_EPOCH);
            assert!(l.pending_work().unwrap().is_complete());
        }
    }

    #[test]
    fn multi_batch_clean_rows_advance_cursor_without_false_stall() {
        let _assets = TestAssetsGuard::load_if_needed();
        let dir = TempDir::new().unwrap();
        let local = StorageRoot::from_path(dir.path()).unwrap();
        let creds = Arc::new(InMemoryCredentialStore::default());
        let store = AccountRegistryStore::new(local.clone());
        let acc = store
            .register_verified(
                AccountId::new("ACC_MULTIBATCH").unwrap(),
                Some("MultiBatch"),
                Utc::now(),
            )
            .unwrap();
        let paths = AccountPaths::new(local.clone(), acc.key());
        let persistence = AccountPersistencePaths::for_profile(&paths).unwrap();

        LootDatabase::open_writer(persistence.loot_database(), None)
            .unwrap()
            .close()
            .unwrap();

        // Insert 200 clean loot drops (> 3 batches of 64) and queue loot-024-names
        // so multiple consecutive batches advance `cursor` with `changed == false`.
        {
            let conn = rusqlite::Connection::open(persistence.loot_database()).unwrap();
            for i in 1..=200i64 {
                conn.execute(
                    "INSERT INTO loot_drops (id, timestamp, dungeon, map_seed, char_id, char_name, class_id, fame, bag_type, mob_type, mob_name)
                     VALUES (?1, ?2, 'Realm', 1, 1, 'Hero', 782, 1000, 1280, 100, 'The Forgotten King')",
                    rusqlite::params![i, 1_700_000_000 + i],
                )
                .unwrap();
            }
            conn.execute(
                "INSERT INTO legacy_loot_repairs (repair_id, ordinal, cutoff, complete)
                 VALUES ('loot-024-names', 26, 200, 0)",
                [],
            )
            .unwrap();
        }

        let outcome = run_all_account_sweep(
            &local,
            None,
            creds,
            SweepConfig {
                mode: SweepMode::Foreground,
                stamped_by: "0.23.0-test".to_string(),
                active_account: None,
                progress_tx: None,
            },
        );
        assert_eq!(
            outcome,
            SweepOutcome::Stamped {
                accounts_swept: 1,
                abandoned_repairs: 0,
            }
        );
    }

    #[test]
    fn save_to_root_preserves_higher_on_disk_compat_epoch() {
        let dir = TempDir::new().unwrap();
        let local = StorageRoot::from_path(dir.path()).unwrap();

        let mut stamped = Settings::default();
        stamped.compat_epoch = CURRENT_EPOCH;
        stamped.save_to_root(&local).unwrap();

        // A stale in-memory Settings with compat_epoch = 0 must not downgrade the stamp.
        let stale = Settings::default();
        assert_eq!(stale.compat_epoch, 0);
        stale.save_to_root(&local).unwrap();

        let reloaded = Settings::load_explicit(&dir.path().join("settings.json")).unwrap();
        assert_eq!(reloaded.compat_epoch, CURRENT_EPOCH);
    }
}
