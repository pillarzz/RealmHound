//! Historical fixture corpus tests for Phase 1 bridge release (`vB`).
//!
//! Proves that every historical fixture (flat-layout v1, Windows roaming-only
//! legacy data, mid-backfill combat+loot pair, multi-account with an inactive
//! second account, poison repair rows, quarantine leftovers, and fresh profile
//! with `logs/` present) behaves correctly under Layer 1/2 classification and
//! reaches Epoch 1 with zero pending repairs and checkpointed DBs after `vB`
//! migration + sweep.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use chrono::Utc;
use realmhound_core::account::{
    AccountId, AccountPaths, AccountPersistencePaths, AccountRegistryStore,
    InMemoryCredentialStore, StartupResolution, StartupResolver,
};
use realmhound_core::combat::CombatDatabase;
use realmhound_core::compat::{self, classify_with_min_epoch, DataState, CURRENT_EPOCH};
use realmhound_core::compat_sweep::{run_all_account_sweep, SweepConfig, SweepMode, SweepOutcome};
use realmhound_core::loot::LootDatabase;
use realmhound_core::settings::{Settings, SETTINGS_VERSION};
use realmhound_core::storage::StorageRoot;
use realmhound_core::vault::AccountData;
use tempfile::TempDir;

fn fixtures_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/compat")
}

fn copy_dir_recursive(src: &Path, dst: &Path) {
    fs::create_dir_all(dst).unwrap();
    for entry in fs::read_dir(src).unwrap() {
        let entry = entry.unwrap();
        let src_path = entry.path();
        let dst_path = dst.join(entry.file_name());
        if src_path.is_dir() {
            copy_dir_recursive(&src_path, &dst_path);
        } else {
            fs::copy(&src_path, &dst_path).unwrap();
        }
    }
}

fn load_minimal_assets() {
    let manager = realmhound_core::assets::get_asset_manager();
    if manager.is_loaded() {
        return;
    }
    let dir = TempDir::new().unwrap();
    fs::write(
        dir.path().join("ObjectID.list"),
        concat!(
            "100;The Forgotten King;Character;;;;ENEMY,BOSS;The Forgotten King\n",
            "45712;Crystal Worm Mother;Character;;;;ENEMY,BOSS;Crystal Worm Mother\n",
        ),
    )
    .unwrap();
    manager.set_assets_dir(dir.path());
    assert!(manager.try_load(), "{:?}", manager.last_error());
}

fn assert_wal_truncated(db_path: &Path) {
    let wal_path = PathBuf::from(format!("{}-wal", db_path.display()));
    if wal_path.exists() {
        assert_eq!(
            fs::metadata(&wal_path).unwrap().len(),
            0,
            "WAL file should be truncated after stamping: {}",
            wal_path.display()
        );
    }
}

fn assert_epoch_one_stamped(local: &StorageRoot, roaming: Option<&StorageRoot>) {
    assert_eq!(compat::read_local_epoch(local), CURRENT_EPOCH);
    let settings = Settings::load_explicit(&local.path().join("settings.json")).unwrap();
    assert_eq!(settings.version, SETTINGS_VERSION);
    assert_eq!(settings.compat_epoch, CURRENT_EPOCH);
    assert_eq!(
        classify_with_min_epoch(local, roaming, 1),
        DataState::Supported(CURRENT_EPOCH)
    );

    let store = AccountRegistryStore::new(local.clone());
    let reconciled = store.reconcile().unwrap();
    for entry in reconciled.registry.accounts() {
        let paths = AccountPaths::new(local.clone(), entry.key());
        let persistence = AccountPersistencePaths::for_profile(&paths).unwrap();
        if persistence.combat_database().exists() {
            let db = CombatDatabase::open_reader_at(persistence.combat_database()).unwrap();
            assert_eq!(db.read_compat_epoch().unwrap(), CURRENT_EPOCH);
            assert!(db.pending_work().unwrap().is_complete());
            assert_wal_truncated(persistence.combat_database());
        }
        if persistence.loot_database().exists() {
            let db = LootDatabase::open_reader_at(persistence.loot_database()).unwrap();
            assert_eq!(db.read_compat_epoch().unwrap(), CURRENT_EPOCH);
            assert!(db.pending_work().unwrap().is_complete());
            assert_wal_truncated(persistence.loot_database());
        }
    }
}

#[test]
fn fixture_flat_layout_v1_migrates_and_stamps_to_epoch_1() {
    load_minimal_assets();
    let temp = TempDir::new().unwrap();
    let local = StorageRoot::from_path(temp.path()).unwrap();
    copy_dir_recursive(&fixtures_root().join("flat-layout-v1"), temp.path());
    fs::write(
        temp.path().join("account_data.json"),
        serde_json::to_vec(&AccountData::new()).unwrap(),
    )
    .unwrap();
    fs::write(temp.path().join("access_token.txt"), b"legacy-token").unwrap();

    // Seed flat-layout combat + loot DBs.
    let flat_combat = temp.path().join("combat_history.db");
    let flat_loot = temp.path().join("loot_history.db");
    CombatDatabase::open_writer(&flat_combat)
        .unwrap()
        .close()
        .unwrap();
    LootDatabase::open_writer(&flat_loot, Some(&flat_combat))
        .unwrap()
        .close()
        .unwrap();

    // Before vB runs: Layer 1 at min_epoch=1 flags NeedsBridge without mutating.
    assert_eq!(
        classify_with_min_epoch(&local, None, 1),
        DataState::NeedsBridge { found: 0 }
    );

    // Run vB StartupResolver (migrates flat layout) then drop SelectedStartup to release lock.
    let creds = Arc::new(InMemoryCredentialStore::default());
    let outcome = StartupResolver::new(local.clone(), None, creds.clone()).resolve_startup();
    assert!(matches!(outcome.resolution, StartupResolution::Selected(_)));
    drop(outcome);

    // Run vB all-account sweep.
    let sweep = run_all_account_sweep(
        &local,
        None,
        creds,
        SweepConfig {
            mode: SweepMode::Foreground,
            stamped_by: "0.23.0-bridge".to_string(),
            active_account: None,
            progress_tx: None,
        },
    );
    assert_eq!(
        sweep,
        SweepOutcome::Stamped {
            accounts_swept: 1,
            abandoned_repairs: 0,
        }
    );
    assert!(!temp.path().join("access_token.txt").exists());
    assert_epoch_one_stamped(&local, None);
}

#[test]
fn fixture_roaming_only_legacy_data_detected_and_stamps_to_epoch_1() {
    load_minimal_assets();
    let local_dir = TempDir::new().unwrap();
    let roaming_dir = TempDir::new().unwrap();
    let local = StorageRoot::from_path(local_dir.path()).unwrap();
    let roaming = StorageRoot::from_path(roaming_dir.path()).unwrap();
    copy_dir_recursive(&fixtures_root().join("roaming-only"), roaming_dir.path());

    // Roaming-only legacy data is NOT Fresh; at min_epoch=1 it needs a bridge.
    assert_eq!(
        classify_with_min_epoch(&local, Some(&roaming), 1),
        DataState::NeedsBridge { found: 0 }
    );

    // Run vB StartupResolver (quarantines unknown roaming cache -> Discovery).
    let creds = Arc::new(InMemoryCredentialStore::default());
    let outcome =
        StartupResolver::new(local.clone(), Some(roaming.clone()), creds.clone()).resolve_startup();
    let StartupResolution::Discovery(discovery) = outcome.resolution else {
        panic!("expected Discovery after quarantining unknown roaming cache");
    };
    // Complete discovery by verifying an account, then relaunch StartupResolver
    // so the migration journal transitions AwaitingAttribution -> Complete.
    discovery
        .register_and_select(
            AccountId::new("FIXTURE_ROAMING_ACC").unwrap(),
            Some("RoamingHero"),
            Utc::now(),
        )
        .unwrap();
    drop(discovery);

    let relaunch =
        StartupResolver::new(local.clone(), Some(roaming.clone()), creds.clone()).resolve_startup();
    assert!(matches!(
        relaunch.resolution,
        StartupResolution::Selected(_)
    ));
    drop(relaunch);

    let sweep = run_all_account_sweep(
        &local,
        Some(&roaming),
        creds,
        SweepConfig {
            mode: SweepMode::Foreground,
            stamped_by: "0.23.0-bridge".to_string(),
            active_account: None,
            progress_tx: None,
        },
    );
    assert_eq!(
        sweep,
        SweepOutcome::Stamped {
            accounts_swept: 1,
            abandoned_repairs: 0,
        }
    );
    assert_epoch_one_stamped(&local, Some(&roaming));
}

#[test]
fn fixture_mid_backfill_paired_dbs_complete_and_stamp_to_epoch_1() {
    load_minimal_assets();
    let temp = TempDir::new().unwrap();
    let local = StorageRoot::from_path(temp.path()).unwrap();
    let creds = Arc::new(InMemoryCredentialStore::default());
    let store = AccountRegistryStore::new(local.clone());
    let entry = store
        .register_verified(
            AccountId::new("FIXTURE_MID_BACKFILL").unwrap(),
            Some("MidBackfill"),
            Utc::now(),
        )
        .unwrap();
    store.select(entry.key(), Utc::now()).unwrap();

    let paths = AccountPaths::new(local.clone(), entry.key());
    let persistence = AccountPersistencePaths::for_profile(&paths).unwrap();
    CombatDatabase::open_writer(persistence.combat_database())
        .unwrap()
        .close()
        .unwrap();
    LootDatabase::open_writer(
        persistence.loot_database(),
        Some(persistence.combat_database()),
    )
    .unwrap()
    .close()
    .unwrap();

    // Seed mid-backfill incomplete rows in both combat and loot repair tables.
    {
        let c = rusqlite::Connection::open(persistence.combat_database()).unwrap();
        c.execute(
            "INSERT OR REPLACE INTO historical_repairs (repair_id, cutoff, cursor, complete)
             VALUES ('encounter-grouping-v1', 10, 0, 0)",
            [],
        )
        .unwrap();
        let l = rusqlite::Connection::open(persistence.loot_database()).unwrap();
        l.execute(
            "INSERT OR REPLACE INTO legacy_loot_repairs (repair_id, ordinal, cutoff, complete)
             VALUES ('loot-024-names', 26, 10, 0)",
            [],
        )
        .unwrap();
    }

    let sweep = run_all_account_sweep(
        &local,
        None,
        creds,
        SweepConfig {
            mode: SweepMode::Foreground,
            stamped_by: "0.23.0-bridge".to_string(),
            active_account: None,
            progress_tx: None,
        },
    );
    assert_eq!(
        sweep,
        SweepOutcome::Stamped {
            accounts_swept: 1,
            abandoned_repairs: 0,
        }
    );
    assert_epoch_one_stamped(&local, None);
}

#[test]
fn fixture_multi_account_inactive_second_account_and_poison_row_stamps_to_epoch_1() {
    load_minimal_assets();
    let temp = TempDir::new().unwrap();
    let local = StorageRoot::from_path(temp.path()).unwrap();
    let creds = Arc::new(InMemoryCredentialStore::default());
    let store = AccountRegistryStore::new(local.clone());

    let active = store
        .register_verified(
            AccountId::new("FIXTURE_ACTIVE").unwrap(),
            Some("Active"),
            Utc::now(),
        )
        .unwrap();
    let inactive = store
        .register_verified(
            AccountId::new("FIXTURE_INACTIVE").unwrap(),
            Some("Inactive"),
            Utc::now(),
        )
        .unwrap();
    store.select(active.key(), Utc::now()).unwrap();

    for key in [active.key(), inactive.key()] {
        let paths = AccountPaths::new(local.clone(), key);
        let persistence = AccountPersistencePaths::for_profile(&paths).unwrap();
        CombatDatabase::open_writer(persistence.combat_database())
            .unwrap()
            .close()
            .unwrap();
        LootDatabase::open_writer(
            persistence.loot_database(),
            Some(persistence.combat_database()),
        )
        .unwrap()
        .close()
        .unwrap();
    }

    // Inject poison rows into the inactive account's combat and loot DBs.
    let inactive_persistence =
        AccountPersistencePaths::for_profile(&AccountPaths::new(local.clone(), inactive.key()))
            .unwrap();
    {
        let c = rusqlite::Connection::open(inactive_persistence.combat_database()).unwrap();
        c.execute(
            "INSERT INTO historical_repairs (repair_id, cutoff, complete)
             VALUES ('poison-combat-repair', 5, 0)",
            [],
        )
        .unwrap();
        let l = rusqlite::Connection::open(inactive_persistence.loot_database()).unwrap();
        l.execute(
            "INSERT INTO legacy_loot_repairs (repair_id, ordinal, cutoff, complete)
             VALUES ('poison-loot-repair', 0, 5, 0)",
            [],
        )
        .unwrap();
    }

    let sweep = run_all_account_sweep(
        &local,
        None,
        creds,
        SweepConfig {
            mode: SweepMode::Foreground,
            stamped_by: "0.23.0-bridge".to_string(),
            active_account: None,
            progress_tx: None,
        },
    );
    assert_eq!(
        sweep,
        SweepOutcome::Stamped {
            accounts_swept: 2,
            abandoned_repairs: 2,
        }
    );
    assert_epoch_one_stamped(&local, None);
}

#[test]
fn fixture_fresh_with_logs_and_quarantine_leftovers_classify_as_fresh() {
    for fixture_name in ["fresh-with-logs", "quarantine-leftovers"] {
        let temp = TempDir::new().unwrap();
        copy_dir_recursive(&fixtures_root().join(fixture_name), temp.path());
        let local = StorageRoot::from_path(temp.path()).unwrap();
        assert_eq!(
            classify_with_min_epoch(&local, None, 1),
            DataState::Fresh,
            "fixture {fixture_name} must classify as Fresh"
        );
    }
}

#[test]
fn packaging_compat_manifest_config_is_valid_json() {
    let config_path =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../packaging/compat-manifest.json");
    let raw = fs::read_to_string(&config_path).expect("read packaging/compat-manifest.json");
    let parsed: serde_json::Value = serde_json::from_str(&raw).expect("valid JSON");
    assert_eq!(parsed["requires_epoch"].as_u64(), Some(0));
    assert!(parsed["steps"].is_array());
}
