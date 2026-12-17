//! Compatibility epochs and Layer 1 startup data classification.
//!
//! A compat epoch is a coarse milestone separate from individual SQLite or
//! settings schema versions:
//!
//! - Epoch `0`: Unstamped (all existing installations prior to the bridge
//!   release).
//! - Epoch `1`: Flat layout migrated, settings v9+, Windows legacy credentials
//!   purged, combat/loot DBs at target schema with zero pending historical
//!   repairs, and all three stamps written (`rh_meta`, `settings.json`,
//!   `compat.json`).
//!
//! Layer 1 classification ([`classify`]) inspects only `compat.json`,
//! `settings.json`, and an explicit allowlist of app-data paths across both
//! `local` and optional Windows `roaming` roots. It never opens SQLite
//! databases and never mutates disk.

use std::fs;
use std::io;
use std::path::Path;

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::storage::{write_json_atomic, BackupPolicy, StorageError, StorageRoot};

/// Compat epoch written by this build once all migrations and backfills finish.
pub const CURRENT_EPOCH: u32 = 1;

/// Minimum compat epoch this build can open directly without a bridge release.
///
/// Bridge release `vB` keeps this at `0` so unstamped installations open and
/// stamp themselves to Epoch `1`.
pub const MIN_SUPPORTED_EPOCH: u32 = 0;

/// Maximum consecutive non-transient failures before an async historical repair
/// row is marked abandoned (`complete = 2`) so a poison row cannot wedge a
/// user on the bridge release forever.
pub const MAX_REPAIR_RETRIES: i64 = 5;

/// Repair progress row states stored in the `complete` column.
pub const REPAIR_STATUS_PENDING: i64 = 0;
pub const REPAIR_STATUS_COMPLETE: i64 = 1;
pub const REPAIR_STATUS_ABANDONED: i64 = 2;

/// Schema for the per-database compat epoch stamp table.
pub const RH_META_SCHEMA: &str = "
    CREATE TABLE IF NOT EXISTS rh_meta (
        id INTEGER PRIMARY KEY CHECK (id = 1),
        compat_epoch INTEGER NOT NULL
    );
";

/// Summary of historical repair progress rows in a database.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PendingSummary {
    /// Incomplete (`complete = 0`) historical repair rows.
    pub pending_repairs: usize,
    /// Completed (`complete = 1`) historical repair rows.
    pub completed_repairs: usize,
    /// Abandoned (`complete = 2`) poison repair rows.
    pub abandoned_repairs: usize,
}

impl PendingSummary {
    /// Whether zero historical repairs remain pending.
    pub fn is_complete(&self) -> bool {
        self.pending_repairs == 0
    }

    /// Total number of tracked historical repair rows.
    pub fn total(&self) -> usize {
        self.pending_repairs + self.completed_repairs + self.abandoned_repairs
    }
}

/// Error returned by Layer 2 database compatibility checks on open.
#[derive(Debug, Error)]
pub enum CompatDbError {
    #[error(
        "database compat epoch {found_epoch} (schema v{user_version}) is below minimum supported epoch {min_supported_epoch} and requires a bridge release"
    )]
    NeedsBridge {
        found_epoch: u32,
        user_version: i32,
        min_supported_epoch: u32,
    },
    #[error(transparent)]
    Sqlite(#[from] rusqlite::Error),
}

/// Error returned when stamping `rh_meta.compat_epoch` on a database.
#[derive(Debug, Error)]
pub enum CompatStampError {
    #[error("cannot stamp compat epoch: schema user_version is {found}, expected {expected}")]
    SchemaVersionMismatch { found: i32, expected: i32 },
    #[error("cannot stamp compat epoch: {remaining} historical repair(s) still pending")]
    PendingRepairs { remaining: usize },
    #[error(transparent)]
    Sqlite(#[from] rusqlite::Error),
}

/// Layer 2 check run in a read-only transaction before any schema migration.
///
/// Returns `Ok(None)` for a brand-new empty database (`user_version == 0` and
/// no user tables), `Ok(Some(found_epoch))` for an existing supported database,
/// or `Err(CompatDbError::NeedsBridge)` if `found_epoch < min_supported_epoch`.
pub fn check_db_compat_epoch(
    conn: &rusqlite::Connection,
    min_supported_epoch: u32,
) -> Result<Option<u32>, CompatDbError> {
    conn.execute_batch("BEGIN DEFERRED")?;
    let result = (|| {
        let user_version: i32 =
            conn.query_row("PRAGMA user_version", [], |row| row.get(0))?;
        let has_tables: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name NOT LIKE 'sqlite_%')",
            [],
            |row| row.get(0),
        )?;
        if user_version == 0 && !has_tables {
            return Ok(None);
        }
        let found_epoch = read_rh_meta_epoch(conn)?;
        if found_epoch < min_supported_epoch {
            return Err(CompatDbError::NeedsBridge {
                found_epoch,
                user_version,
                min_supported_epoch,
            });
        }
        Ok(Some(found_epoch))
    })();
    let _ = conn.execute_batch("ROLLBACK");
    result
}

/// Read `rh_meta.compat_epoch` from an open SQLite connection, returning `0`
/// if the table or row does not exist.
pub fn read_rh_meta_epoch(conn: &rusqlite::Connection) -> rusqlite::Result<u32> {
    let has_meta: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='rh_meta')",
        [],
        |row| row.get(0),
    )?;
    if !has_meta {
        return Ok(0);
    }
    let epoch: Option<i64> = conn
        .query_row(
            "SELECT compat_epoch FROM rh_meta WHERE id = 1",
            [],
            |row| row.get(0),
        )
        .ok();
    Ok(epoch.and_then(|v| u32::try_from(v).ok()).unwrap_or(0))
}

/// Return whether a SQLite error is transient lock contention rather than a
/// deterministic row/query failure.
pub fn is_transient_sqlite_error(err: &rusqlite::Error) -> bool {
    matches!(
        err.sqlite_error_code(),
        Some(rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked)
    )
}

/// Root-relative filename of the top-level compatibility marker.
pub const COMPAT_MARKER_FILE: &str = "compat.json";

/// Frozen list of local-root paths from `flat_layout_inventory()` that count
/// as existing app data (excluding global-only directories such as `logs/`,
/// `captures/`, `assets/`, `sounds/custom/`, and `quarantine/`).
pub const FROZEN_LOCAL_LEGACY_PATHS: &[&str] = &[
    "account_data.json",
    "characters_cache.json",
    "live_vault.json",
    "loot_history.db",
    "combat_history.db",
    "quests.json",
    "char_list.xml",
    "imports/dungeon.stats",
    "logs/chat",
    "event_notification_log.csv",
    "watchlist_detections.log",
    "access_token.txt",
    "party_sightings.json",
    "party_snapshot.json",
    "debug",
    "account_listPowerUpStats.xml",
    "missions_getClientSeasons.xml",
    "missions_getPlayerMissions.xml",
    "assets/enchantments16x16_export.png",
    "assets/debug_sprites",
    "assets/debug_mapobjects_subatlases",
    "watchlist.txt",
];

/// Frozen list of Windows Roaming (`%APPDATA%\RealmHound`) legacy paths.
pub const FROZEN_ROAMING_LEGACY_PATHS: &[&str] = &["characters_cache.json"];

/// Non-legacy local-root app data paths checked by Layer 1.
const LOCAL_CURRENT_DATA_PATHS: &[&str] = &["settings.json", "accounts.json", "accounts"];

/// Top-level marker written atomically at `<local>/compat.json` after all DBs
/// and settings have been stamped.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompatMarker {
    pub epoch: u32,
    pub stamped_by: String,
}

/// Result of Layer 1 startup classification.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DataState {
    /// No app data exists in either root (ignoring `logs/` and `quarantine/`).
    Fresh,
    /// Existing data is at or above the minimum supported epoch.
    Supported(u32),
    /// Existing data is below the minimum supported epoch and requires a bridge
    /// release before this version may touch it.
    NeedsBridge { found: u32 },
}

/// Strictly read `compat.json` from `local` without mutating disk.
///
/// Returns `None` if the file is missing, unreadable, a symlink, or corrupt.
pub fn read_marker(local: &StorageRoot) -> Option<CompatMarker> {
    let path = local.ensure_no_links(COMPAT_MARKER_FILE).ok()?;
    let contents = fs::read_to_string(path).ok()?;
    serde_json::from_str(&contents).ok()
}

/// Return the stamped compat epoch from `compat.json`, or `0` when missing or
/// unreadable/corrupt.
pub fn read_local_epoch(local: &StorageRoot) -> u32 {
    read_marker(local).map_or(0, |marker| marker.epoch)
}

/// Atomically write `compat.json` at `local` via temp-file + rename.
pub fn write_marker(local: &StorageRoot, marker: &CompatMarker) -> Result<(), StorageError> {
    write_json_atomic(local, COMPAT_MARKER_FILE, marker, BackupPolicy::None)
}

/// Return whether either `local` or optional Windows `roaming` contains any
/// recognized RealmHound app data.
///
/// Uses an explicit allowlist rather than checking whether directories are
/// empty, because `init_logging()` creates `logs/` before `StartupResolver`
/// runs and `quarantine/legacy-unassigned/` leftovers must be ignored.
pub fn has_any_app_data(local: &StorageRoot, roaming: Option<&StorageRoot>) -> bool {
    if has_any_path(local, LOCAL_CURRENT_DATA_PATHS)
        || has_any_path(local, FROZEN_LOCAL_LEGACY_PATHS)
        || has_top_level_db(local)
    {
        return true;
    }
    if let Some(roaming) = roaming {
        if has_any_path(roaming, FROZEN_ROAMING_LEGACY_PATHS) || has_top_level_db(roaming) {
            return true;
        }
    }
    false
}

/// Classify the installation state using [`MIN_SUPPORTED_EPOCH`].
///
/// Reads only `compat.json`, `settings.json`, and directory metadata; never
/// opens SQLite databases or writes to disk.
pub fn classify(local: &StorageRoot, roaming: Option<&StorageRoot>) -> DataState {
    classify_with_min_epoch(local, roaming, MIN_SUPPORTED_EPOCH)
}

/// Classify the installation state against an explicit minimum supported epoch.
pub fn classify_with_min_epoch(
    local: &StorageRoot,
    roaming: Option<&StorageRoot>,
    min_supported_epoch: u32,
) -> DataState {
    let marker = read_marker(local);
    if marker.is_none() && !has_any_app_data(local, roaming) {
        return DataState::Fresh;
    }

    let marker_epoch = marker.map_or(0, |m| m.epoch);
    let found = match read_settings_epoch(local) {
        Some(settings_epoch) => marker_epoch.min(settings_epoch),
        None => marker_epoch,
    };

    if found < min_supported_epoch {
        DataState::NeedsBridge { found }
    } else {
        DataState::Supported(found)
    }
}

#[derive(Deserialize)]
struct SettingsEpochProbe {
    #[serde(default)]
    compat_epoch: u32,
}

/// Strictly read-only probe of `settings.json`'s `compat_epoch` field.
///
/// Returns `None` when `settings.json` does not exist; returns `Some(0)` if
/// the file exists but cannot be parsed.
fn read_settings_epoch(local: &StorageRoot) -> Option<u32> {
    let path = match local.ensure_no_links("settings.json") {
        Ok(path) => path,
        Err(_) => return Some(0),
    };
    match fs::read_to_string(&path) {
        Ok(contents) => match serde_json::from_str::<SettingsEpochProbe>(&contents) {
            Ok(probe) => Some(probe.compat_epoch),
            Err(_) => Some(0),
        },
        Err(err) if err.kind() == io::ErrorKind::NotFound => None,
        Err(_) => Some(0),
    }
}

fn has_any_path(root: &StorageRoot, relative_paths: &[&str]) -> bool {
    relative_paths.iter().any(|rel| {
        root.resolve(rel)
            .ok()
            .and_then(|path| fs::symlink_metadata(path).ok())
            .is_some()
    })
}

fn has_top_level_db(root: &StorageRoot) -> bool {
    let Ok(entries) = fs::read_dir(root.path()) else {
        return false;
    };
    for entry in entries.flatten() {
        if has_db_extension(&entry.path()) {
            return true;
        }
    }
    false
}

fn has_db_extension(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("db"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::account::migration::inventory::{
        flat_layout_inventory, SourceClass, SourceLocation,
    };
    use tempfile::TempDir;

    fn temp_root() -> (TempDir, StorageRoot) {
        let dir = TempDir::new().unwrap();
        let root = StorageRoot::from_path(dir.path()).unwrap();
        (dir, root)
    }

    #[test]
    fn marker_round_trip_and_corrupt_defaults_to_zero() {
        let (_dir, local) = temp_root();
        assert_eq!(read_marker(&local), None);
        assert_eq!(read_local_epoch(&local), 0);

        let marker = CompatMarker {
            epoch: CURRENT_EPOCH,
            stamped_by: "0.23.0".to_string(),
        };
        write_marker(&local, &marker).unwrap();
        assert_eq!(read_marker(&local), Some(marker));
        assert_eq!(read_local_epoch(&local), CURRENT_EPOCH);

        fs::write(local.path().join(COMPAT_MARKER_FILE), "{not valid json").unwrap();
        assert_eq!(read_marker(&local), None);
        assert_eq!(read_local_epoch(&local), 0);
    }

    #[test]
    fn fresh_install_ignores_logs_and_quarantine() {
        let (_dir, local) = temp_root();
        let (_rdir, roaming) = temp_root();

        fs::create_dir_all(local.path().join("logs")).unwrap();
        fs::write(local.path().join("logs/realmhound.log"), "started").unwrap();
        fs::create_dir_all(local.path().join("quarantine/legacy-unassigned")).unwrap();
        fs::write(
            local.path().join("quarantine/legacy-unassigned/loot_history.db"),
            "old",
        )
        .unwrap();

        assert!(!has_any_app_data(&local, Some(&roaming)));
        assert_eq!(
            classify_with_min_epoch(&local, Some(&roaming), 1),
            DataState::Fresh
        );
    }

    #[test]
    fn roaming_only_legacy_data_triggers_needs_bridge() {
        let (_dir, local) = temp_root();
        let (_rdir, roaming) = temp_root();

        fs::write(roaming.path().join("characters_cache.json"), "{}").unwrap();

        assert!(has_any_app_data(&local, Some(&roaming)));
        assert_eq!(
            classify_with_min_epoch(&local, Some(&roaming), 1),
            DataState::NeedsBridge { found: 0 }
        );
        // At MIN_SUPPORTED_EPOCH = 0, still Supported(0).
        assert_eq!(
            classify(&local, Some(&roaming)),
            DataState::Supported(0)
        );
    }

    #[test]
    fn local_legacy_chat_log_and_db_detected() {
        let (_dir, local) = temp_root();
        fs::create_dir_all(local.path().join("logs/chat")).unwrap();
        assert!(has_any_app_data(&local, None));

        let (_dir2, local2) = temp_root();
        fs::write(local2.path().join("custom.db"), "sqlite").unwrap();
        assert!(has_any_app_data(&local2, None));
    }

    #[test]
    fn classify_requires_both_compat_json_and_settings_epoch() {
        let (_dir, local) = temp_root();
        fs::write(
            local.path().join("settings.json"),
            r#"{"version": 9, "compat_epoch": 0}"#,
        )
        .unwrap();
        write_marker(
            &local,
            &CompatMarker {
                epoch: 1,
                stamped_by: "0.23.0".to_string(),
            },
        )
        .unwrap();

        // settings.json still at epoch 0 -> conservative found = 0.
        assert_eq!(
            classify_with_min_epoch(&local, None, 1),
            DataState::NeedsBridge { found: 0 }
        );

        fs::write(
            local.path().join("settings.json"),
            r#"{"version": 9, "compat_epoch": 1}"#,
        )
        .unwrap();
        assert_eq!(
            classify_with_min_epoch(&local, None, 1),
            DataState::Supported(1)
        );
    }

    #[test]
    fn frozen_allowlist_covers_every_non_global_flat_layout_item() {
        for item in flat_layout_inventory(true) {
            if item.class == SourceClass::Global {
                continue;
            }
            let rel = item
                .source
                .to_string_lossy()
                .replace(std::path::MAIN_SEPARATOR, "/");
            match item.location {
                SourceLocation::Local => {
                    assert!(
                        FROZEN_LOCAL_LEGACY_PATHS.contains(&rel.as_str()),
                        "missing local legacy path in FROZEN_LOCAL_LEGACY_PATHS: {rel}"
                    );
                }
                SourceLocation::Roaming => {
                    assert!(
                        FROZEN_ROAMING_LEGACY_PATHS.contains(&rel.as_str()),
                        "missing roaming legacy path in FROZEN_ROAMING_LEGACY_PATHS: {rel}"
                    );
                }
            }
        }
    }
}
