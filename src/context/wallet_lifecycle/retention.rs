//! Time-based retention of storage-upgrade backups and of the legacy shielded files.

use super::*;
use std::time::SystemTime;

/// What one retention pass did.
#[derive(Debug, Default)]
pub struct BackupPruneReport {
    /// Expired backups deleted. Undercounts when a location fails part-way.
    pub deleted: usize,
    /// Expired legacy shielded files deleted. Undercounts on a failure.
    pub deleted_legacy_shielded: usize,
    /// The first failure; the remaining expired backups are retried the next time
    /// wallet data opens.
    pub failure: Option<TaskError>,
}

/// Every database in `data_dir` whose upgrade backups the global retention covers:
/// the shared app database and each network's wallet database.
pub(crate) fn retained_backup_databases(data_dir: &std::path::Path) -> Vec<std::path::PathBuf> {
    std::iter::once(crate::wallet_backend::app_database_path(data_dir))
        .chain(
            crate::wallet_backend::all_networks()
                .into_iter()
                .map(|network| crate::wallet_backend::wallet_database_path(data_dir, network)),
        )
        .collect()
}

/// Plaintext shielded databases an earlier release left in each network's SPV directory.
/// Nothing reads them; retention expires them, and their SQLite sidecars, like backups.
const LEGACY_SHIELDED_FILES: [&str; 2] = ["det-shielded.sqlite", "shielded-commitment-tree.sqlite"];

/// Delete every network's legacy shielded files last modified more than `max_age` ago.
/// Only regular files in real (not symlinked) directories are deleted, because a link
/// may lead into another profile's data; attempts all and returns the first failure.
fn prune_expired_legacy_shielded_files(
    data_dir: &Path,
    max_age: std::time::Duration,
    now: SystemTime,
) -> std::io::Result<usize> {
    // Missing, a symlink or not a directory: nothing to prune there.
    let is_real_dir = |path: &Path| match std::fs::symlink_metadata(path) {
        Ok(metadata) => Ok(metadata.is_dir()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    };
    let (mut deleted, mut first_error) = (0, None);
    for network in crate::wallet_backend::all_networks() {
        let intent = DeletionIntent::NetworkClear { data_dir, network };
        let spv_dir = spv_storage_dir(data_dir, network);
        let scannable = match spv_dir.parent() {
            Some(root) => is_real_dir(root).and_then(|real| {
                if real {
                    is_real_dir(&spv_dir)
                } else {
                    Ok(false)
                }
            }),
            None => Ok(false),
        };
        match scannable {
            Ok(true) => {}
            Ok(false) => continue,
            Err(error) => {
                first_error.get_or_insert(error);
                continue;
            }
        }
        for name in LEGACY_SHIELDED_FILES {
            for suffix in ["", "-wal", "-shm", "-journal"] {
                let path = spv_dir.join(format!("{name}{suffix}"));
                let outcome = std::fs::symlink_metadata(&path).and_then(|metadata| {
                    if metadata.is_file()
                        && crate::model::backup_retention::backup_expired(
                            metadata.modified()?,
                            now,
                            max_age,
                        )
                    {
                        delete_file(&path, intent).map(|()| 1)
                    } else {
                        Ok(0)
                    }
                });
                match outcome {
                    Ok(count) => deleted += count,
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => {
                        first_error.get_or_insert(error);
                    }
                }
            }
        }
    }
    first_error.map_or(Ok(deleted), Err)
}

impl AppContext {
    /// Delete expired upgrade and legacy backups of every database in the data directory,
    /// keeping each database's newest usable one, and expired legacy shielded files;
    /// attempts all and reports the first failure.
    pub(crate) fn prune_expired_upgrade_backups(&self) -> BackupPruneReport {
        let now = SystemTime::now();
        let mut report = BackupPruneReport::default();
        let retention = match self.backup_retention() {
            Ok(retention) => retention,
            Err(source) => {
                report.failure = Some(TaskError::BackupRetentionRead { source });
                return report;
            }
        };
        let Some(max_age) = retention.max_age() else {
            return report;
        };
        let backups = retained_backup_databases(self.data_dir())
            .into_iter()
            .map(|database| {
                crate::wallet_backend::platform_compatibility::prune_expired_backups(
                    &database, max_age, now,
                )
            })
            .chain(std::iter::once(
                crate::database::legacy_backups::prune_expired(self.data_dir(), max_age, now),
            ))
            .map(|outcome| (outcome, false));
        let legacy_shielded = std::iter::once((
            prune_expired_legacy_shielded_files(self.data_dir(), max_age, now),
            true,
        ));
        for (outcome, is_legacy_shielded) in backups.chain(legacy_shielded) {
            match outcome {
                Ok(count) if is_legacy_shielded => report.deleted_legacy_shielded += count,
                Ok(count) => report.deleted += count,
                Err(source) => {
                    report
                        .failure
                        .get_or_insert(TaskError::UpgradeBackupCleanup { source });
                }
            }
        }
        if report.deleted > 0 || report.deleted_legacy_shielded > 0 {
            tracing::info!(
                deleted = report.deleted,
                deleted_legacy_shielded = report.deleted_legacy_shielded,
                ?retention,
                "Deleted expired upgrade backups and legacy shielded files"
            );
        }
        report
    }

    /// [`Self::prune_expired_upgrade_backups`] with any failure logged; it never fails
    /// the surrounding operation.
    pub(crate) fn prune_expired_upgrade_backups_best_effort(&self) -> BackupPruneReport {
        let report = self.prune_expired_upgrade_backups();
        match &report.failure {
            Some(error @ TaskError::BackupRetentionRead { .. }) => tracing::warn!(
                ?error,
                "Backup retention setting unreadable; no upgrade backups are deleted until the setting is saved again"
            ),
            Some(error) => tracing::warn!(
                ?error,
                "Expired upgrade backups or legacy shielded files could not all be checked or deleted; retrying when wallet data next opens"
            ),
            None => {}
        }
        report
    }
}

#[cfg(test)]
mod tests {
    use crate::context::test_support::test_app_context;
    use crate::model::backup_retention::BackupRetention;
    use std::path::Path;
    use std::time::{Duration, SystemTime};

    const DAY: Duration = Duration::from_secs(24 * 60 * 60);

    fn pruned(ctx: &crate::context::AppContext) -> usize {
        let report = ctx.prune_expired_upgrade_backups();
        assert!(report.failure.is_none(), "{:?}", report.failure);
        report.deleted
    }

    /// Legacy shielded files deleted by one pass, which must delete no backup.
    fn pruned_legacy(ctx: &crate::context::AppContext) -> usize {
        let report = ctx.prune_expired_upgrade_backups();
        assert!(report.failure.is_none(), "{:?}", report.failure);
        assert_eq!(report.deleted, 0, "no backup is planted");
        report.deleted_legacy_shielded
    }

    fn write_aged(path: &Path, age: Duration) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, b"backup").unwrap();
        std::fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(SystemTime::now() - age)
            .unwrap();
    }

    struct Fixture {
        expired: Vec<std::path::PathBuf>,
        fresh: Vec<std::path::PathBuf>,
    }

    fn backups(ctx: &crate::context::AppContext) -> Fixture {
        let dir = ctx.data_dir();
        let [app, wallet] = [
            crate::wallet_backend::app_database_path(dir),
            crate::wallet_backend::wallet_database_path(dir, ctx.network),
        ];
        let bridge = crate::wallet_backend::platform_compatibility::bridge_backup_path;
        let expired = vec![
            bridge(&app, "old"),
            bridge(&wallet, "old"),
            dir.join("backups/data_backup_20000101_000000.db"),
        ];
        let fresh = vec![
            bridge(&app, "new"),
            bridge(&wallet, "new"),
            dir.join("backups")
                .join(crate::database::legacy_backups::backup_file_name(
                    chrono::Utc::now(),
                )),
        ];
        for path in &expired {
            write_aged(path, DAY * 120);
        }
        for path in &fresh {
            write_aged(path, DAY);
        }
        Fixture { expired, fresh }
    }

    #[test]
    fn startup_retention_deletes_only_expired_backups() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = test_app_context(tmp.path());
        let fixture = backups(&ctx);

        assert_eq!(pruned(&ctx), 3);

        assert!(fixture.expired.iter().all(|path| !path.exists()));
        assert!(fixture.fresh.iter().all(|path| path.exists()));
    }

    #[test]
    fn shorter_retention_deletes_more() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = test_app_context(tmp.path());
        ctx.set_backup_retention(BackupRetention::DeleteAfterDays(200))
            .unwrap();
        let fixture = backups(&ctx);
        assert_eq!(pruned(&ctx), 0);

        ctx.set_backup_retention(BackupRetention::DeleteAfterDays(30))
            .unwrap();
        assert_eq!(pruned(&ctx), 3);
        assert!(fixture.fresh.iter().all(|path| path.exists()));
    }

    #[test]
    fn retention_is_global_across_networks() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = test_app_context(tmp.path());
        let other = dash_sdk::dpp::dashcore::Network::Mainnet;
        assert_ne!(ctx.network, other);
        let database = crate::wallet_backend::wallet_database_path(ctx.data_dir(), other);
        let auto = platform_wallet_storage::default_auto_backup_dir(&database);
        let expired = auto.join("pre-migration-det-mainnet-1-to-2-20000101T000000Z.db");
        let newest = auto.join("pre-migration-det-mainnet-2-to-3-20000102T000000Z.db");
        write_aged(&expired, DAY * 400);
        write_aged(&newest, DAY * 300);

        assert_eq!(pruned(&ctx), 1);
        assert!(
            !expired.exists(),
            "another network's expired backup is pruned"
        );
        assert!(
            newest.exists(),
            "the newest backup of each database is kept"
        );
        assert!(
            !crate::wallet_backend::platform_compatibility::backup_lock_path(
                &crate::wallet_backend::wallet_database_path(
                    ctx.data_dir(),
                    dash_sdk::dpp::dashcore::Network::Devnet
                )
            )
            .unwrap()
            .exists(),
            "a database without backups is not locked or touched"
        );
    }

    /// Every legacy shielded file (and SQLite sidecar) under `network`'s SPV directory.
    fn legacy_shielded_files(
        dir: &Path,
        network: dash_sdk::dpp::dashcore::Network,
    ) -> Vec<std::path::PathBuf> {
        let spv = crate::wallet_backend::spv_storage_dir(dir, network);
        ["det-shielded.sqlite", "shielded-commitment-tree.sqlite"]
            .into_iter()
            .flat_map(|name| {
                ["", "-wal", "-shm", "-journal"].map(|suffix| spv.join(format!("{name}{suffix}")))
            })
            .collect()
    }

    #[test]
    fn retention_deletes_expired_legacy_shielded_files_of_every_network() {
        use dash_sdk::dpp::dashcore::Network;
        let tmp = tempfile::tempdir().unwrap();
        let ctx = test_app_context(tmp.path());
        let dir = ctx.data_dir();
        let expired: Vec<_> = [Network::Testnet, Network::Mainnet]
            .into_iter()
            .flat_map(|network| legacy_shielded_files(dir, network))
            .collect();
        let fresh = legacy_shielded_files(dir, Network::Devnet);
        let spv = crate::wallet_backend::spv_storage_dir(dir, Network::Testnet);
        let unrelated = [
            spv.join("peers.dat"),
            spv.join("det-shielded.sqlite.bak"),
            crate::wallet_backend::shielded_database_path(dir, Network::Testnet),
        ];
        for path in expired.iter().chain(&unrelated) {
            write_aged(path, DAY * 120);
        }
        for path in &fresh {
            write_aged(path, DAY);
        }

        assert_eq!(pruned_legacy(&ctx), expired.len());

        assert!(expired.iter().all(|path| !path.exists()));
        assert!(fresh.iter().chain(&unrelated).all(|path| path.exists()));
    }

    #[cfg(unix)]
    #[test]
    fn retention_never_follows_a_symlinked_legacy_shielded_file() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = test_app_context(tmp.path());
        let target = ctx.data_dir().join("notes.txt");
        write_aged(&target, DAY * 120);
        let link = legacy_shielded_files(ctx.data_dir(), ctx.network).remove(0);
        std::fs::create_dir_all(link.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(&target, &link).unwrap();

        assert_eq!(pruned_legacy(&ctx), 0);

        assert!(link.symlink_metadata().is_ok(), "the link is kept");
        assert!(target.exists(), "the link target is kept");
    }

    /// A symlinked `spv` or network directory may lead into another profile's data:
    /// retention never prunes through it.
    #[cfg(unix)]
    #[test]
    fn retention_never_prunes_through_a_symlinked_spv_directory() {
        for link_spv_root in [false, true] {
            let tmp = tempfile::tempdir().unwrap();
            let ctx = test_app_context(tmp.path());
            let other_profile = tempfile::tempdir().unwrap();
            let network_dir = crate::wallet_backend::spv_storage_dir(ctx.data_dir(), ctx.network);
            let (link, target) = if link_spv_root {
                let root = network_dir.parent().unwrap().to_owned();
                (
                    root.clone(),
                    other_profile.path().join(root.file_name().unwrap()),
                )
            } else {
                (
                    network_dir.clone(),
                    other_profile.path().join("spv-network"),
                )
            };
            let foreign = legacy_shielded_files(ctx.data_dir(), ctx.network)
                .into_iter()
                .map(|path| target.join(path.strip_prefix(&link).unwrap()))
                .collect::<Vec<_>>();
            for path in &foreign {
                write_aged(path, DAY * 120);
            }
            std::fs::create_dir_all(link.parent().unwrap()).unwrap();
            std::os::unix::fs::symlink(&target, &link).unwrap();

            assert_eq!(
                pruned_legacy(&ctx),
                0,
                "symlinked spv root: {link_spv_root}"
            );
            assert!(
                foreign.iter().all(|path| path.exists()),
                "files behind a symlinked directory are kept (spv root: {link_spv_root})"
            );
        }
    }

    /// A refused file is reported, and every other expired legacy file is still deleted.
    #[cfg(unix)]
    #[test]
    fn retention_reports_a_refused_legacy_shielded_file_and_deletes_the_rest() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = test_app_context(tmp.path());
        let mut files = legacy_shielded_files(ctx.data_dir(), ctx.network);
        for path in &files {
            write_aged(path, DAY * 120);
        }
        let linked = files.remove(0);
        std::fs::hard_link(&linked, ctx.data_dir().join("linked-copy")).unwrap();

        let report = ctx.prune_expired_upgrade_backups();

        assert!(
            matches!(
                report.failure,
                Some(crate::backend_task::error::TaskError::UpgradeBackupCleanup { .. })
            ),
            "{:?}",
            report.failure
        );
        assert!(linked.exists(), "a hard-linked file is never deleted");
        assert!(
            files.iter().all(|path| !path.exists()),
            "the other expired files are still deleted"
        );
    }

    /// An SPV directory that cannot be inspected is reported, never a silent success.
    #[cfg(unix)]
    #[test]
    fn retention_reports_an_unreadable_spv_directory() {
        use std::os::unix::fs::PermissionsExt;
        if !crate::test_support::file_modes_deny_access() {
            eprintln!("skipped: file modes do not deny this process access");
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let ctx = test_app_context(tmp.path());
        let file = legacy_shielded_files(ctx.data_dir(), ctx.network).remove(0);
        write_aged(&file, DAY * 120);
        let spv_root = file.parent().unwrap().parent().unwrap().to_owned();
        let set_mode = |mode| {
            std::fs::set_permissions(&spv_root, std::fs::Permissions::from_mode(mode)).unwrap()
        };
        set_mode(0o600);

        let report = ctx.prune_expired_upgrade_backups();
        set_mode(0o700);

        assert!(
            matches!(
                report.failure,
                Some(crate::backend_task::error::TaskError::UpgradeBackupCleanup { .. })
            ),
            "{:?}",
            report.failure
        );
        assert!(file.exists());
    }

    #[test]
    fn keep_forever_keeps_legacy_shielded_files() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = test_app_context(tmp.path());
        ctx.set_backup_retention(BackupRetention::KeepForever)
            .unwrap();
        let files = legacy_shielded_files(ctx.data_dir(), ctx.network);
        for path in &files {
            write_aged(path, DAY * 4000);
        }

        assert_eq!(pruned_legacy(&ctx), 0);
        assert!(files.iter().all(|path| path.exists()));
    }

    #[test]
    fn database_in_use_is_skipped_not_failed() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = test_app_context(tmp.path());
        let fixture = backups(&ctx);
        let wallet = crate::wallet_backend::wallet_database_path(ctx.data_dir(), ctx.network);
        let lock =
            crate::wallet_backend::platform_compatibility::backup_lock_path(&wallet).unwrap();
        let held = std::fs::File::create(&lock).unwrap();
        held.try_lock().unwrap();

        let report = ctx.prune_expired_upgrade_backups();
        assert!(report.failure.is_none(), "{:?}", report.failure);
        assert_eq!(
            report.deleted, 2,
            "app and legacy backups; the locked wallet is skipped"
        );
        assert!(fixture.expired[1].exists());
    }
}
