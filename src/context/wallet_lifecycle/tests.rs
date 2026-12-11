use super::*;
use crate::app_dir::{ensure_data_dir_exists, ensure_env_file};
use crate::backend_task::TaskResult;
use crate::context::AppContext;
use crate::context::connection_status::ConnectionStatus;
use crate::context::migration_status::{MigrationState, MigrationStep};
use crate::database::test_helpers::create_database_at_path;
use crate::model::secret::Secret;
use crate::utils::egui_mpsc::SenderAsync;
use crate::utils::tasks::TaskManager;
use crate::wallet_backend::wallet_database_path;
use dash_sdk::dpp::key_wallet::ChildIndex;
use platform_wallet::changeset::PersistenceErrorKind;

/// Build an offline `AppContext` for testnet in an isolated temp dir. No
/// network I/O happens at construction: the SDK and Core client are built
/// from bundled `.env` addresses but connect lazily. The `TempDir` must
/// outlive the context — its drop deletes the data dir.
fn offline_testnet_context() -> (Arc<AppContext>, SenderAsync<TaskResult>, tempfile::TempDir) {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let (ctx, sender) = offline_testnet_context_at(temp_dir.path());
    (ctx, sender, temp_dir)
}

/// Build an offline testnet `AppContext` rooted at an existing `data_dir`.
/// Splitting this out lets a test build a second, independent context over
/// the *same* on-disk sidecars to simulate a process restart (cold boot).
fn offline_testnet_context_at(
    data_dir: &std::path::Path,
) -> (Arc<AppContext>, SenderAsync<TaskResult>) {
    let db =
        Arc::new(create_database_at_path(&data_dir.join("data.db")).expect("create test database"));
    offline_testnet_context_with_db(data_dir, db)
}

/// Build an offline testnet `AppContext` whose `data.db` went through the
/// **real** `Database::initialize` fresh-install path (the path production
/// uses at `app.rs:322`), which gates the legacy `wallet`/`wallet_addresses`
/// tables OUT. Use this for fresh-install regression tests; the default
/// helper force-creates those tables via `create_tables(true)`.
fn offline_testnet_context_fresh_init(
    data_dir: &std::path::Path,
) -> (Arc<AppContext>, SenderAsync<TaskResult>) {
    let db_file = data_dir.join("data.db");
    let db = crate::database::Database::new(&db_file).expect("create fresh test database");
    db.initialize(&db_file)
        .expect("fresh Database::initialize should succeed");
    offline_testnet_context_with_db(data_dir, Arc::new(db))
}

fn offline_testnet_context_with_db(
    data_dir: &std::path::Path,
    db: Arc<crate::database::Database>,
) -> (Arc<AppContext>, SenderAsync<TaskResult>) {
    let data_dir = data_dir.to_path_buf();
    ensure_env_file(&data_dir).expect("write .env");

    let subtasks = Arc::new(TaskManager::new());
    let connection_status = Arc::new(ConnectionStatus::new());
    let egui_ctx = egui::Context::default();
    let app_kv = AppContext::open_app_kv(&data_dir).expect("open app k/v");
    let secret_store = AppContext::open_secret_store(&data_dir).expect("open secret store");

    let ctx = AppContext::new(
        data_dir,
        Network::Testnet,
        db,
        subtasks,
        connection_status,
        egui_ctx,
        app_kv,
        secret_store,
        crate::model::user_role::UserRoleCell::default(),
    )
    .expect("AppContext::new should succeed offline with bundled testnet config");

    let (tx, _rx) = tokio::sync::mpsc::channel::<TaskResult>(32);
    let sender = SenderAsync::new(tx, ctx.egui_ctx().clone());
    (ctx, sender)
}

/// Recursively copy a directory tree. Cold-boot tests reopen wallet state
/// over a fresh path (identical on-disk bytes) to sidestep the persister's
/// single-open advisory lock a lingering subtask may still hold.
fn copy_dir_recursive(src: &std::path::Path, dst: &std::path::Path) {
    ensure_data_dir_exists(dst).expect("create secure destination directory");
    for entry in std::fs::read_dir(src).expect("read_dir") {
        let entry = entry.expect("dir entry");
        let from = entry.path();
        let to = dst.join(entry.file_name());
        if from.is_dir() {
            copy_dir_recursive(&from, &to);
        } else {
            std::fs::copy(&from, &to).expect("copy file");
        }
    }
}

/// Process-global serialization lock for tests that tear a wallet backend
/// down and immediately rebuild it over the *same* on-disk path. The
/// upstream persister enforces a single open per `det-<network>.sqlite`
/// (`WalletStorageError::AlreadyOpen`); a bootstrap subtask spawned by
/// `ensure_wallet_backend` may keep its `Arc<WalletBackend>` — and that
/// open's advisory lock — alive a beat past `stop_spv`, so under parallel
/// scheduling the reopen can lose the race. Serializing these reopen tests
/// removes the scheduler pressure so the lingering subtask drops the old
/// handle before the reopen. Mirrors `support::data_dir_lock` in the
/// kittest suite. Held across awaits, hence a `tokio::sync::Mutex`.
async fn backend_reopen_lock() -> tokio::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::OnceLock<tokio::sync::Mutex<()>> = std::sync::OnceLock::new();
    LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
        .lock()
        .await
}

/// Before the wallet seam is wired, the `wallet_backend()` gate must fail
/// fast with the typed `WalletBackendNotYetWired` rather than handing back a
/// half-built backend. This is the gate the speculative pre-wire callers
/// were tripping.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn wallet_backend_gate_errors_when_not_wired() {
    let (ctx, _sender, _tmp) = offline_testnet_context();

    let err = ctx
        .wallet_backend()
        .expect_err("wallet_backend() must fail before the backend is wired");
    assert!(
        matches!(err, TaskError::WalletBackendNotYetWired),
        "expected WalletBackendNotYetWired, got: {err:?}"
    );
}

/// Wiring the backend must not start chain sync: `ensure_wallet_backend`
/// builds the seam but leaves the upstream run loop unstarted, so the start
/// latch stays low until the chokepoint (or a manual Connect) starts it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn wiring_does_not_start_chain_sync() {
    let (ctx, sender, _tmp) = offline_testnet_context();

    ctx.ensure_wallet_backend(sender)
        .await
        .expect("ensure_wallet_backend should succeed offline");
    let backend = ctx
        .wallet_backend()
        .expect("backend must be wired after ensure_wallet_backend");
    assert!(
        !backend.is_started(),
        "wiring alone must not start chain sync"
    );

    backend.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shielded_store_startup_failure_explains_manual_recovery() {
    let (ctx, sender, _tmp) = offline_testnet_context();
    let path = ctx.data_dir().join("det-testnet-shielded.sqlite");
    let corrupt = b"not a SQLite database";
    std::fs::write(&path, corrupt).expect("write corrupt shielded store");

    let error = ctx
        .prepare_storage(sender)
        .await
        .expect_err("storage preparation must fail");
    let TaskError::ShieldedStoreOpenFailed {
        path: failed_path,
        source,
    } = &error
    else {
        panic!("expected a shielded store open failure, got {error:?}");
    };
    assert_eq!(failed_path, &path);
    assert!(matches!(
        source.as_ref(),
        platform_wallet::error::PlatformWalletError::ShieldedStoreError(_)
    ));
    let message = error.to_string();
    assert!(message.contains(&path.display().to_string()), "{message}");
    let mut remaining = message.as_str();
    for step in [
        "Your wallets and keys are still saved",
        "free space",
        "wait at least 15 minutes after your most recent shielded payment, transfer, unshield or withdrawal",
        "including those to your own wallets",
        "close the app",
        "back up the file together with any matching files ending in -wal, -shm, or -journal",
        "Delete the file and those matching files manually",
        "Reopen the app",
        "create a new file",
        "Wait for the sync to finish",
        "check your shielded balances to confirm the rebuild",
        "Do not repeat a payment that arrived",
        "do not resend one you are unsure about based on the balance alone",
    ] {
        remaining = remaining
            .split_once(step)
            .unwrap_or_else(|| panic!("missing or out of order: {step:?} in {message}"))
            .1;
    }
    assert_eq!(std::fs::read(&path).expect("read shielded store"), corrupt);
}

/// Once a context has completed storage preparation, later chokepoint calls
/// return without replaying the drain or overwriting another migration status.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn repeated_storage_preparation_preserves_the_published_status() {
    let (ctx, sender, _tmp) = offline_testnet_context();

    ctx.prepare_storage(sender.clone())
        .await
        .expect("first preparation should succeed offline");
    ctx.migration_status().set_state(MigrationState::Running {
        step: MigrationStep::Shielded,
    });

    ctx.prepare_storage(sender)
        .await
        .expect("completed preparation should fast-path");

    assert!(matches!(
        ctx.migration_status().state().as_ref(),
        MigrationState::Running {
            step: MigrationStep::Shielded
        }
    ));

    if let Ok(backend) = ctx.wallet_backend() {
        backend.shutdown().await;
    }
}

/// The async chokepoint wires the backend and starts chain sync in one call,
/// so a caller need not have wired the backend beforehand. Pins the
/// "ensure-then-start" sequencing the GUI/MCP/network-switch paths share.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ensure_wallet_backend_and_start_spv_wires_then_starts() {
    let (ctx, sender, _tmp) = offline_testnet_context();

    assert!(
        ctx.wallet_backend().is_err(),
        "precondition: backend unwired before the chokepoint"
    );

    ctx.ensure_wallet_backend_and_start_spv(sender)
        .await
        .expect("chokepoint should wire then start offline");

    let backend = ctx
        .wallet_backend()
        .expect("backend must be wired after the chokepoint");
    assert!(
        backend.is_started(),
        "chokepoint must have started chain sync"
    );

    backend.shutdown().await;
}

/// The Disconnect chokepoint must produce a *visible* state change: after a
/// successful start, `stop_spv` stops chain sync IN PLACE — keeping the
/// backend wired for a restart — and settles the indicator on `Stopped` /
/// `Disconnected`. Regression guard ensuring the Disconnect button drives
/// the overall state out of its active value while preserving the backend.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_spv_in_place_keeps_backend_and_disconnects_indicator() {
    use crate::context::connection_status::OverallConnectionState;

    let (ctx, sender, _tmp) = offline_testnet_context();

    ctx.ensure_wallet_backend_and_start_spv(sender)
        .await
        .expect("chokepoint should wire then start offline");
    assert!(
        ctx.wallet_backend().is_ok(),
        "precondition: backend wired after start"
    );
    // Simulate a session that reached quorum readiness, so the disconnect
    // has a flag to re-arm.
    ctx.connection_status().set_masternodes_ready(true);

    ctx.stop_spv().await;

    let backend = ctx
        .wallet_backend()
        .expect("stop_spv must KEEP the backend wired for restart-in-place (NOT unwire it)");
    assert!(
        !backend.is_started(),
        "stop_spv must re-arm the start latch so the next Connect can restart"
    );
    assert!(
        !ctx.connection_status().masternodes_ready(),
        "stop_spv must re-arm the quorum gate so the next reconnect waits for masternode re-sync"
    );
    assert_eq!(
        ctx.connection_status().spv_status(),
        SpvStatus::Stopped,
        "stop_spv must leave the SPV indicator Stopped"
    );
    assert_eq!(
        ctx.connection_status().overall_state(),
        OverallConnectionState::Disconnected,
        "stop_spv must leave the overall state Disconnected"
    );
    assert_eq!(
        ctx.connection_status().spv_connected_peers(),
        0,
        "stop_spv must clear the live peer count"
    );
}

/// `stop_spv` is idempotent: calling it with no wired backend must not panic
/// and must still settle the indicator on `Stopped` / `Disconnected`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_spv_is_idempotent_without_a_wired_backend() {
    use crate::context::connection_status::OverallConnectionState;

    let (ctx, _sender, _tmp) = offline_testnet_context();
    assert!(
        ctx.wallet_backend().is_err(),
        "precondition: backend unwired"
    );

    ctx.stop_spv().await;

    assert_eq!(ctx.connection_status().spv_status(), SpvStatus::Stopped);
    assert_eq!(
        ctx.connection_status().overall_state(),
        OverallConnectionState::Disconnected
    );
}

/// Restart-in-place reconnect: a same-network Disconnect → Connect keeps the
/// SAME `WalletBackend` (and its `Arc<SqlitePersister>`) wired, so the
/// persister DB is never closed/reopened and `AlreadyOpen` is impossible by
/// construction — the retry below only absorbs a storage-lock timing window,
/// not a release barrier. Drives the real production path: `stop_spv()`
/// (in-place) then `ensure_wallet_backend_and_start_spv()`.
///
/// Validated offline (passes now): the backend pointer is identical across
/// disconnect→connect (reuse, not rebuild); `is_started()` is cleared by
/// `stop_spv` and re-set by the reconnect (latch + gate re-armed); the
/// reconnect returns `Ok` with no `AlreadyOpen`.
///
/// Upstream Q3 race protection now lives in the pinned platform rev: all
/// three coordinators (incl. `platform_address_sync` since b4506492) gate
/// their cancel-slot clear on `background_generation`, so a rapid restart of
/// the SAME instance cannot leak an uncancellable / duplicate loop. This
/// offline test asserts the DET-level reuse/restart contract; it does not
/// itself force the timing race — full live behavior is covered by the
/// network-gated (`#[ignore]`d) backend-e2e B-reconnect test.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reconnect_restart_in_place_reuses_backend() {
    use crate::context::connection_status::OverallConnectionState;

    let _reopen_guard = backend_reopen_lock().await;

    let (ctx, sender, _tmp) = offline_testnet_context();

    ctx.ensure_wallet_backend_and_start_spv(sender.clone())
        .await
        .expect("initial start should wire then start offline");
    let first = ctx.wallet_backend().expect("backend wired after start");
    assert!(first.is_started(), "initial start must latch the backend");
    let first_ptr = Arc::as_ptr(&first);
    drop(first);

    // Disconnect IN PLACE via the production chokepoint: the backend stays
    // wired (slot not taken), the start latch is re-armed, the indicator
    // settles on Disconnected.
    ctx.stop_spv().await;
    let after_stop = ctx
        .wallet_backend()
        .expect("stop_spv must KEEP the backend wired for restart-in-place");
    assert!(
        !after_stop.is_started(),
        "stop_spv must re-arm the start latch (is_started == false)"
    );
    assert_eq!(
        ctx.connection_status().overall_state(),
        OverallConnectionState::Disconnected,
        "stop_spv must settle the indicator on Disconnected"
    );
    assert!(
        !ctx.connection_status().masternodes_ready(),
        "stop_spv must re-arm the quorum gate (masternodes_ready == false)"
    );
    drop(after_stop);

    // Reconnect: `ensure_wallet_backend` fast-paths on the populated slot
    // (no `WalletBackend::new`, no `SqlitePersister::open`), so the SAME
    // instance restarts — structurally immune to `AlreadyOpen`.
    // dash-spv's storage flock can remain observable briefly after stop returns.
    // This test-only retry is bounded so genuine restart regressions still fail.
    let mut attempt = 0u32;
    loop {
        attempt += 1;
        match ctx
            .ensure_wallet_backend_and_start_spv(sender.clone())
            .await
        {
            Ok(()) => break,
            Err(_) if attempt < 6 => {
                let backoff_ms = 25u64 * (1u64 << (attempt - 1));
                tokio::time::sleep(std::time::Duration::from_millis(backoff_ms)).await;
            }
            Err(e) => panic!(
                "reconnect should restart the SAME backend in place after {attempt} attempts: {e}"
            ),
        }
    }
    let second = ctx
        .wallet_backend()
        .expect("backend still wired after reconnect");
    assert_eq!(
        first_ptr,
        Arc::as_ptr(&second),
        "restart-in-place must REUSE the same backend, not rebuild it"
    );
    assert!(
        second.is_started(),
        "reconnect must restart chain sync on the reused backend's re-armed latch"
    );

    second.shutdown().await;
}

/// Two genuinely-parallel first-open attempts on the SAME never-wired context
/// must NOT race into a double `WalletBackend::new` / `SqlitePersister::open`.
/// The upstream persister is single-open-per-path, so a concurrent double-open
/// errors — `WalletStorageError::AlreadyOpen` against a live persister (the
/// reported production symptom) or a DB-init race on a fresh file.
///
/// This guards the GUI's `finalize_network_switch` fast path, which spawns a
/// `wallet-backend-eager-init` subtask on every switch with no re-entrancy
/// guard: a rapid switch-away-and-back to the same (already-cached) network
/// fires a second eager-init for the same context before the first finishes
/// wiring. `ensure_wallet_backend` serializes them behind the per-context
/// `wallet_backend_build` mutex with a double-checked slot — the first builds
/// and stores, the second re-checks under the guard, sees the populated slot,
/// and no-ops. One open, one shared backend, no error. The eager-init entry
/// `ensure_wallet_backend_and_start_spv` delegates its open to exactly this
/// function, so guarding the open here covers that path too.
///
/// Deleting the guard (fast-path recheck + build mutex + post-guard recheck)
/// makes both racers reach `WalletBackend::new` and the second's open fails —
/// verified: the test then panics on the `must succeed` expectation.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_ensure_wallet_backend_does_not_double_open() {
    let (ctx, sender, _tmp) = offline_testnet_context();
    assert!(
        ctx.wallet_backend().is_err(),
        "precondition: backend must be unwired before the concurrent race"
    );

    let ctx_a = Arc::clone(&ctx);
    let ctx_b = Arc::clone(&ctx);
    let sender_a = sender.clone();
    let sender_b = sender.clone();
    let a = tokio::spawn(async move { ctx_a.ensure_wallet_backend(sender_a).await });
    let b = tokio::spawn(async move { ctx_b.ensure_wallet_backend(sender_b).await });
    let (ra, rb) = tokio::join!(a, b);

    ra.expect("first-open task A must not panic")
        .expect("concurrent first-open A must succeed — a double-open would error");
    rb.expect("first-open task B must not panic")
        .expect("concurrent first-open B must succeed — a double-open would error");

    // Exactly one backend was built and both racers converged on it (first
    // writer wins; the second no-ops on the populated slot).
    let backend = ctx
        .wallet_backend()
        .expect("backend must be wired after the concurrent open");

    backend.shutdown().await;
}

/// A failure at the (fallible) wiring step must surface — the
/// chokepoint returns `Err` AND flips the SPV indicator to `Error`, so the
/// user does not silently fall back to `Disconnected` with no feedback.
///
/// Induces the wiring failure offline by planting a regular file where the
/// per-network SPV storage directory would be created: `WalletBackend::new`
/// calls `create_dir_all(data_dir/spv/testnet)`, which cannot succeed when a
/// path component (`spv`) is a file rather than a directory.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn chokepoint_wiring_failure_flips_indicator_to_error() {
    let (ctx, sender, _tmp) = offline_testnet_context();

    // Block the SPV storage dir creation: a file at `data_dir/spv` makes
    // `create_dir_all(.../spv/testnet)` fail deterministically (no reliance
    // on filesystem permissions, which root can bypass in CI).
    std::fs::write(ctx.data_dir().join("spv"), b"not a directory")
        .expect("plant blocking file at the spv path");

    assert_ne!(
        ctx.connection_status.spv_status(),
        SpvStatus::Error,
        "precondition: indicator must not already be in the Error state"
    );

    let err = ctx
        .ensure_wallet_backend_and_start_spv(sender)
        .await
        .expect_err("wiring must fail when the spv path is blocked by a file");
    assert!(
        matches!(err, TaskError::FileSystem { .. }),
        "expected a FileSystem wiring error, got: {err:?}"
    );

    assert_eq!(
        ctx.connection_status.spv_status(),
        SpvStatus::Error,
        "wiring failure must flip the SPV indicator to Error"
    );
}

/// A failure inside `WalletBackend::start` must be returned, mark the
/// indicator as `Error`, and re-arm the start latch for a retry.
///
/// Wiring succeeds first. A directory is then planted at dash-spv's lock-file
/// path, so `DiskStorageManager::new` fails during `SpvRuntime::start`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn chokepoint_spv_start_failure_is_returned_and_retryable() {
    let (ctx, sender, _tmp) = offline_testnet_context();

    ctx.ensure_wallet_backend(sender.clone())
        .await
        .expect("backend wiring should succeed before the start failure");
    let backend = ctx
        .wallet_backend()
        .expect("backend must be wired before start");
    let spv_lock_path = backend.spv_storage_dir().with_extension("lock");
    std::fs::create_dir(&spv_lock_path)
        .expect("plant a directory where dash-spv expects its lock file");

    let err = ctx
        .ensure_wallet_backend_and_start_spv(sender.clone())
        .await
        .expect_err("SPV initialization failure must be returned");
    assert!(
        matches!(err, TaskError::WalletBackend { .. }),
        "expected a WalletBackend start error, got: {err:?}"
    );
    assert_eq!(
        ctx.connection_status.spv_status(),
        SpvStatus::Error,
        "SPV initialization failure must flip the indicator to Error"
    );
    assert!(
        !backend.is_started(),
        "failed SPV initialization must re-arm the start latch"
    );

    ctx.ensure_wallet_backend_and_start_spv(sender)
        .await
        .expect_err("a retry must reach the still-failing SPV initialization");
    assert!(
        ctx.connection_status.begin_spv_stop(),
        "Disconnect must claim teardown from the Error state"
    );
    ctx.stop_spv().await;

    backend.shutdown().await;
}

/// Concurrent callers that join the same failing SPV start must both receive
/// its typed error rather than letting the start-latch loser report success.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_spv_start_failure_is_returned_to_every_caller() {
    let (ctx, sender, _tmp) = offline_testnet_context();

    ctx.ensure_wallet_backend(sender)
        .await
        .expect("backend wiring should succeed before the start failure");
    let backend = ctx
        .wallet_backend()
        .expect("backend must be wired before start");
    let spv_lock_path = backend.spv_storage_dir().with_extension("lock");
    std::fs::create_dir(&spv_lock_path)
        .expect("plant a directory where dash-spv expects its lock file");

    // Both callers must join the flight before the immediate storage error can reset it.
    let lifecycle = backend.lock_start_lifecycle_for_test().await;
    let mut start_a = std::pin::pin!(backend.start());
    let mut start_b = std::pin::pin!(backend.start());
    assert!(futures::poll!(&mut start_a).is_pending());
    assert!(futures::poll!(&mut start_b).is_pending());
    drop(lifecycle);
    let (result_a, result_b) = tokio::join!(start_a, start_b);

    let error_a = result_a.expect_err("first caller must receive the SPV start failure");
    let error_b = result_b.expect_err("second caller must receive the SPV start failure");
    let (source_a, source_b) = match (&error_a, &error_b) {
        (
            TaskError::WalletBackend { source: source_a },
            TaskError::WalletBackend { source: source_b },
        ) => (source_a, source_b),
        _ => panic!("expected WalletBackend start errors, got: {error_a:?}, {error_b:?}"),
    };
    assert!(
        Arc::ptr_eq(source_a, source_b),
        "both callers must receive the same shared SPV start error"
    );
    assert!(
        !backend.is_started(),
        "failed shared SPV start must re-arm the start latch"
    );

    backend.shutdown().await;
}

/// A disconnect outranks a start it overtook. The start was dispatched first
/// but reaches the lifecycle lock behind the stop, and must stand down rather
/// than retry on the latch that stop re-armed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_start_overtaken_by_a_disconnect_stands_down() {
    use std::sync::atomic::{AtomicBool, Ordering};

    let (ctx, sender, _tmp) = offline_testnet_context();
    ctx.ensure_wallet_backend(sender)
        .await
        .expect("backend wiring should succeed offline");
    let backend = ctx
        .wallet_backend()
        .expect("backend must be wired before start");
    let still_wanted = AtomicBool::new(true);

    // Queue the stop ahead of the start on the lifecycle lock.
    let lifecycle = backend.lock_start_lifecycle_for_test().await;
    let mut stop = std::pin::pin!(backend.stop_in_place());
    let mut start = std::pin::pin!(backend.start_while(|| still_wanted.load(Ordering::SeqCst)));
    assert!(futures::poll!(&mut stop).is_pending());
    assert!(futures::poll!(&mut start).is_pending());
    still_wanted.store(false, Ordering::SeqCst);
    drop(lifecycle);
    let ((), started) = tokio::join!(stop, start);

    assert!(
        !started.expect("standing down is not a failure"),
        "an overruled start must report that it did not start chain sync"
    );
    assert!(
        !backend.is_started(),
        "a start overtaken by a disconnect must not bring chain sync up"
    );

    backend.shutdown().await;
}

/// The counterpart: a start nobody overruled still retries past the stop it
/// queued behind, so a Connect pressed during a disconnect reconnects.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_start_still_wanted_restarts_after_the_stop_it_queued_behind() {
    let (ctx, sender, _tmp) = offline_testnet_context();
    ctx.ensure_wallet_backend(sender)
        .await
        .expect("backend wiring should succeed offline");
    let backend = ctx
        .wallet_backend()
        .expect("backend must be wired before start");

    let lifecycle = backend.lock_start_lifecycle_for_test().await;
    let mut stop = std::pin::pin!(backend.stop_in_place());
    let mut start = std::pin::pin!(backend.start_while(|| true));
    assert!(futures::poll!(&mut stop).is_pending());
    assert!(futures::poll!(&mut start).is_pending());
    drop(lifecycle);
    let ((), started) = tokio::join!(stop, start);

    assert!(
        started.expect("the retried start should succeed offline"),
        "a start that is still wanted must report chain sync as started"
    );
    assert!(
        backend.is_started(),
        "a start that is still wanted must restart chain sync after the stop"
    );

    backend.shutdown().await;
}

/// Disconnect, then Connect straight away, with the pre-disconnect start still
/// on its way: that start stands down and the Connect's start brings chain
/// sync up, even though it had joined the overruled start's flight.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_connect_after_a_disconnect_starts_while_the_overruled_start_stands_down() {
    let (ctx, sender, _tmp) = offline_testnet_context();
    ctx.ensure_wallet_backend(sender)
        .await
        .expect("backend wiring should succeed offline");
    let backend = ctx
        .wallet_backend()
        .expect("backend must be wired before start");

    // The overruled start reaches the lifecycle lock first; the Connect joins it.
    let lifecycle = backend.lock_start_lifecycle_for_test().await;
    let mut overruled = std::pin::pin!(backend.start_while(|| false));
    let mut connect = std::pin::pin!(backend.start_while(|| true));
    assert!(futures::poll!(&mut overruled).is_pending());
    assert!(futures::poll!(&mut connect).is_pending());
    drop(lifecycle);
    let (overruled, connect) = tokio::join!(overruled, connect);

    assert!(
        !overruled.expect("standing down is not a failure"),
        "the start dispatched before the disconnect must stand down"
    );
    assert!(
        connect.expect("the Connect's start should succeed offline"),
        "the start dispatched by the Connect must report chain sync as started"
    );
    assert!(
        backend.is_started(),
        "a Connect after a disconnect must bring chain sync up"
    );

    backend.shutdown().await;
}

/// Cold-boot signability regression, adapted to the JIT secret model: a
/// no-password wallet must remain signable after a cold-boot hydration
/// without any seed ever being parked in a long-lived cache.
///
/// Under the JIT chokepoint there is no `inner.seeds` cache to fill or
/// clear; signing decrypts the seed just-in-time from the encrypted vault
/// envelope. For a no-password wallet (`uses_password = false`) the
/// chokepoint's unprotected fast-path decrypts with **no passphrase and no
/// prompt** — so the wallet signs whether or not the session cache holds
/// it. This test proves that:
///   1. a freshly-registered no-password wallet signs in-process; and
///   2. after `forget_all_secrets()` wipes the session cache (the exact
///      state a real cold-boot leaves: watch-only, nothing remembered) the
///      wallet STILL signs — the seed is pulled from the vault on demand.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_password_wallet_resignable_via_unlock_chokepoint() {
    let (ctx, sender, _tmp) = offline_testnet_context();
    ctx.ensure_wallet_backend(sender)
        .await
        .expect("ensure_wallet_backend should succeed offline");

    let seed = crate::test_support::keys::seed();
    let wallet = crate::model::wallet::Wallet::new_from_seed(
        seed,
        Network::Testnet,
        Some("cold-boot".to_string()),
        None, // no password
    )
    .expect("build no-password wallet");
    assert!(wallet.is_open(), "a no-password wallet is open on creation");

    let (seed_hash, wallet_arc) = ctx
        .register_wallet(wallet, &seed, WalletOrigin::Fresh)
        .expect("register wallet");
    let backend = ctx.wallet_backend().expect("backend wired");

    // Live (same-process) state: registration wrote the seed envelope to
    // the vault, so the chokepoint can decrypt the no-password seed.
    backend
        .assert_can_sign(&seed_hash)
        .await
        .expect("freshly-registered no-password wallet must sign in-process");

    // Simulate the seedless cold-boot state: wipe the session cache so
    // nothing is remembered (what hydration leaves behind). The wallet is
    // still `Open` for display, but no plaintext seed is cached anywhere.
    backend.forget_all_secrets();
    assert!(
        wallet_arc.read_recover().is_open(),
        "the wallet is still Open after the session cache is dropped"
    );

    // The JIT guarantee: a no-password wallet signs from the vault with no
    // prompt and no cache — the unprotected fast-path covers it.
    backend
        .assert_can_sign(&seed_hash)
        .await
        .expect("no-password wallet must sign after cold-boot via the JIT fast-path");

    backend.shutdown().await;
}

/// Leaving a network must not strand session-cached secrets on the
/// outgoing context. `finalize_network_switch` funnels through
/// [`WalletBackend::forget_all_secrets`]; this exercises that exact call
/// against a populated session cache and asserts it is emptied — the JIT
/// design's eager "no secrets linger across a network change" guarantee.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn network_switch_path_clears_outgoing_session_cache() {
    let (ctx, sender, _tmp) = offline_testnet_context();
    ctx.ensure_wallet_backend(sender)
        .await
        .expect("ensure_wallet_backend should succeed offline");

    let seed = crate::test_support::keys::seed();
    let wallet = crate::model::wallet::Wallet::new_from_seed(
        seed,
        Network::Testnet,
        Some("switching".to_string()),
        None,
    )
    .expect("build wallet");
    let (seed_hash, _wallet_arc) = ctx
        .register_wallet(wallet, &seed, WalletOrigin::Fresh)
        .expect("register wallet");

    let backend = ctx.wallet_backend().expect("backend wired");
    let scope = crate::wallet_backend::SecretScope::HdSeed { seed_hash };

    // Promote the seed into the session cache (what the unlock gesture or a
    // remembered op leaves behind).
    let held = zeroize::Zeroizing::new(seed);
    backend.secret_access().remember_session(
        &scope,
        crate::wallet_backend::SecretPlaintext::HdSeed(&held),
        crate::wallet_backend::RememberPolicy::UntilAppClose,
    );
    assert!(
        backend.secret_access().is_session_cached(&scope),
        "precondition: the seed is session-cached before the switch"
    );

    // The exact call `finalize_network_switch` makes on the outgoing
    // context before leaving it.
    backend.forget_all_secrets();

    assert!(
        !backend.secret_access().is_session_cached(&scope),
        "the outgoing context's session cache must be empty after the switch path runs"
    );

    backend.shutdown().await;
}

/// W1 idempotency: registering the same wallet twice with the
/// upstream backend is a no-op the second time — the wallet is watched once,
/// never double-watched. The pre-fix bug was the *opposite* (a never-watched
/// wallet); this pins that the new writer is also safe to call repeatedly,
/// as both W1 (create/import) and W2 (cold-boot) may fire for one wallet in
/// a single session.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn register_wallet_from_seed_is_idempotent() {
    let (ctx, sender, _tmp) = offline_testnet_context();
    ctx.ensure_wallet_backend(sender)
        .await
        .expect("ensure_wallet_backend should succeed offline");
    let backend = ctx.wallet_backend().expect("backend wired");

    let seed = crate::test_support::keys::seed();
    let wallet = crate::model::wallet::Wallet::new_from_seed(seed, Network::Testnet, None, None)
        .expect("build wallet");
    let seed_hash = wallet.seed_hash();

    assert!(
        !backend.is_wallet_registered(&seed_hash),
        "precondition: wallet must not be registered before the first call"
    );

    backend
        .register_wallet_from_seed(&seed_hash, &seed, Some(0))
        .await
        .expect("first registration must succeed");
    assert!(
        backend.is_wallet_registered(&seed_hash),
        "the wallet must be registered after the first call"
    );
    assert_eq!(
        backend.wallet_count().await,
        1,
        "exactly one wallet is watched after the first registration"
    );

    // Second call: idempotent no-op, no double-watch.
    backend
        .register_wallet_from_seed(&seed_hash, &seed, Some(0))
        .await
        .expect("second registration must be a no-op, not an error");
    assert_eq!(
        backend.wallet_count().await,
        1,
        "a repeat registration must not double-watch the wallet"
    );

    backend.shutdown().await;
}

/// Regression guard for issue #7 (now PASSES — was the bug reproducer).
///
/// Before the upstream fix (platform PR #3828), `WalletAccountCreationOptions::Default`
/// created BOTH a BIP32 account-0 (`m/0'`, depth-1) and a BIP44 account-0
/// (`m/44'/coin'/0'`, depth-3), but the persistor collapsed both
/// `StandardAccountType` variants to the single `account_type` label
/// `"standard"`. They shared the `account_registrations` primary key
/// `(wallet_id, account_type, account_index)`, so the BIP32 row overwrote the
/// BIP44 row via `ON CONFLICT DO UPDATE`. The seedless cold-boot reload then
/// read back the depth-1 xpub, it matched no DET sidecar bridge entry, and the
/// fund-routing gate rejected every wallet -> systematic WalletNotLoaded.
///
/// The fix distinguishes the two standard accounts in the persistor key:
/// the label is now `"standard_bip44"` vs `"standard_bip32"`, so both rows
/// coexist and the BIP44 depth-3 xpub survives alongside the BIP32 one.
/// This guard asserts the post-fix invariant: a current-binary wallet
/// survives create -> persist -> real `load_from_persistor_seedless` -> gate,
/// BOTH standard rows persist, and the stored BIP44 xpub matches the bridge.
///
/// It inspects the persistor `account_registrations` directly (a read-only
/// rusqlite connection) rather than reopening an AppContext, because the
/// offline harness can't release the shared `app_kv` advisory lock to reopen.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn issue7_fresh_persistor_bip44_xpub_matches_det_bridge() {
    let _serialize = backend_reopen_lock().await;
    let temp_dir = tempfile::tempdir().expect("tempdir");

    let seed = crate::test_support::keys::seed();
    let (seed_hash, meta_xpub) = {
        // ---- First boot: create + register through the full W1 path ----
        let (ctx, sender) = offline_testnet_context_at(temp_dir.path());
        ctx.ensure_wallet_backend(sender)
            .await
            .expect("ensure_wallet_backend (first boot)");
        let backend = ctx.wallet_backend().expect("backend wired (first boot)");

        let wallet =
            crate::model::wallet::Wallet::new_from_seed(seed, Network::Testnet, None, None)
                .expect("build wallet");
        let seed_hash = wallet.seed_hash();
        let det_master_bip44 = wallet.master_bip44_ecdsa_extended_public_key;

        // Write the wallet-meta sidecar (the seedless bridge key) DIRECTLY —
        // avoid `register_wallet`, which spawns an upstream-registration
        // subtask that keeps an `Arc<WalletBackend>` (and the shared app_kv
        // handle) alive and blocks the cold-boot reopen below.
        backend
            .wallet_meta()
            .set(
                Network::Testnet,
                &seed_hash,
                &crate::model::wallet::meta::WalletMeta {
                    alias: String::new(),
                    is_main: false,
                    core_wallet_name: None,
                    xpub_encoded: det_master_bip44.encode().to_vec(),
                    uses_password: false,
                    password_hint: None,
                },
            )
            .expect("write wallet-meta sidecar");

        // W1 upstream registration via the REAL create_wallet_from_seed_bytes
        // writer (awaited, no spawn). Confirms the FRESH in-memory create
        // resolves through the gate.
        backend
            .register_wallet_from_seed(&seed_hash, &seed, Some(0))
            .await
            .expect("W1 upstream registration must succeed on first boot");
        assert!(
            backend.is_wallet_registered(&seed_hash),
            "precondition: a fresh in-memory create must resolve through the gate"
        );
        let meta_xpub = det_master_bip44.encode().to_vec();

        backend.shutdown().await;
        // Drain ctx1's subtasks + drop everything so the persistor + app_kv
        // advisory locks release before the cold-boot reopen.
        let _ = ctx.subtasks.shutdown_async().await;
        drop(backend);
        drop(ctx);
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        (seed_hash, meta_xpub)
    };

    // Cold boot over a COPY of the on-disk state: the first context's
    // app_kv/persistor advisory locks can linger in-process, so cold-booting
    // over an identical-bytes copy drives the genuine
    // `load_from_persistor_seedless` inside `WalletBackend::new` without a
    // lock conflict.
    let cold_dir = tempfile::tempdir().expect("cold tempdir");
    copy_dir_recursive(temp_dir.path(), cold_dir.path());

    let cold_boot_registered = {
        let data_dir = cold_dir.path().to_path_buf();
        let app_kv = AppContext::open_app_kv(&data_dir).expect("cold-boot open app k/v");
        let secret_store =
            AppContext::open_secret_store(&data_dir).expect("cold-boot open secret store");
        let db = Arc::new(
            create_database_at_path(&data_dir.join("data.db")).expect("reopen test database"),
        );
        let ctx2 = AppContext::new(
            data_dir,
            Network::Testnet,
            db,
            Arc::new(TaskManager::new()),
            Arc::new(ConnectionStatus::new()),
            egui::Context::default(),
            app_kv,
            secret_store,
            crate::model::user_role::UserRoleCell::default(),
        )
        .expect("cold-boot AppContext::new");
        let (tx, _rx) = tokio::sync::mpsc::channel::<TaskResult>(32);
        let sender2 = SenderAsync::new(tx, ctx2.egui_ctx().clone());
        // ensure_wallet_backend -> WalletBackend::new runs the real
        // load_from_persistor_seedless pass (builds the bridge from the
        // sidecar, loads the persistor, resolves via the fund-routing gate).
        ctx2.ensure_wallet_backend(sender2)
            .await
            .expect("ensure_wallet_backend (cold boot)");
        let backend2 = ctx2.wallet_backend().expect("backend wired (cold boot)");
        let registered = backend2.is_wallet_registered(&seed_hash);
        backend2.shutdown().await;
        let _ = ctx2.subtasks.shutdown_async().await;
        registered
    };
    let _ = seed_hash;

    // Inspect the persistor on disk directly (a fresh read-only rusqlite
    // connection; SQLite allows concurrent readers, so the lingering app_kv
    // handle on the *other* file does not block this). This shows exactly
    // what the seedless reload would read back for the BIP44 account-0 row —
    // the gate's "loaded" side — without needing a second AppContext.
    let persistor_path = wallet_database_path(temp_dir.path(), Network::Testnet);
    let conn = rusqlite::Connection::open_with_flags(
        &persistor_path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .expect("open persistor read-only");
    let rows: Vec<(String, i64, Vec<u8>)> = conn
        .prepare(
            "SELECT account_type, account_index, account_xpub_bytes FROM account_registrations",
        )
        .expect("prepare")
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .expect("query")
        .map(|r| r.expect("row"))
        .collect();

    // The seedless reload needs a BIP44 account-0 ("standard_bip44", 0) row
    // to rebuild the watch-only account the gate reads. If it's absent or
    // under a different key, the gate rejects every wallet on a fresh DB.
    // The label is "standard_bip44" (not the pre-fix "standard"): the fix
    // distinguishes the two StandardAccountType variants so the BIP44 row no
    // longer shares a primary key with — and is no longer overwritten by —
    // the BIP32 account-0 row.
    let bip44_0_blob = rows
        .iter()
        .find(|(at, idx, _)| at == "standard_bip44" && *idx == 0)
        .map(|(_, _, blob)| blob.clone());
    assert!(
        bip44_0_blob.is_some(),
        "persistor has no BIP44 account-0 (standard_bip44,0) row after W1. rows={rows:?}"
    );

    // Coexistence guarantee (the heart of the fix): the BIP32 account-0 row
    // must ALSO survive — the collision used to drop one of the two. People
    // hold funds on the BIP32 m/0' account, so it must never be clobbered.
    let bip32_0_present = rows
        .iter()
        .any(|(at, idx, _)| at == "standard_bip32" && *idx == 0);
    assert!(
        bip32_0_present,
        "persistor lost the BIP32 account-0 (standard_bip32,0) row — the collision fix must keep BOTH standard accounts. rows={rows:?}"
    );

    // The gate invariant: the persisted BIP44 account-0 xpub, decoded exactly
    // as the seedless reload does, must equal DET's sidecar bridge xpub —
    // that equality is what the fund-routing gate checks on a cold boot.
    // Before the fix the stored row was the depth-1 BIP32 xpub, which
    // differed and rejected every wallet.
    {
        use platform_wallet::changeset::AccountRegistrationEntry;
        let blob = bip44_0_blob.unwrap();
        let cfg = bincode::config::standard();
        let (entry, _): (AccountRegistrationEntry, usize) =
            bincode::serde::decode_from_slice(&blob, cfg).expect("decode stored entry");
        let stored_xpub_encoded = entry.account_xpub.encode().to_vec();
        assert_eq!(
            stored_xpub_encoded, meta_xpub,
            "stored BIP44 account-0 xpub must match the DET bridge xpub — the fund-routing gate rejects the wallet otherwise"
        );
    }

    // Primary invariant: a current-binary wallet must survive
    // create -> persist -> real load_from_persistor_seedless -> gate. A
    // failure here means the persistor regressed to storing the depth-1
    // BIP32 row, which would resurrect the systematic WalletNotLoaded.
    assert!(
        cold_boot_registered,
        "a current-binary wallet must resolve after cold-boot seedless reload; \
         a failure here resurrects the systematic WalletNotLoaded on a fresh DB"
    );
}

/// `WalletTask::ListTrackedAssetLocks` reads tracked locks off the UI thread
/// through the App Task System. This drives the production dispatch path
/// (`run_backend_task`) for a registered wallet and asserts it returns the
/// typed `TrackedAssetLocks` result — the route the egui frame loop now uses
/// instead of the deleted in-runtime blocking read. A freshly-registered
/// wallet has no locks, so an empty list is the expected, panic-free result.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn list_tracked_asset_locks_task_returns_typed_result() {
    use crate::backend_task::BackendTask;
    use crate::backend_task::BackendTaskSuccessResult;
    use crate::backend_task::wallet::WalletTask;

    let (ctx, sender, _tmp) = offline_testnet_context();

    let seed = crate::test_support::keys::seed();
    let wallet = crate::model::wallet::Wallet::new_from_seed(seed, Network::Testnet, None, None)
        .expect("build wallet");
    let seed_hash = wallet.seed_hash();
    ctx.register_wallet(wallet, &seed, WalletOrigin::Fresh)
        .expect("register wallet");

    // `run_backend_task` wires the backend on first wallet task and
    // registers the wallet with the upstream manager.
    let result = ctx
        .run_backend_task(
            BackendTask::WalletTask(WalletTask::ListTrackedAssetLocks { seed_hash }),
            sender,
        )
        .await
        .expect("listing tracked asset locks must succeed");

    match result {
        BackendTaskSuccessResult::TrackedAssetLocks {
            seed_hash: got_hash,
            locks,
        } => {
            assert_eq!(
                got_hash, seed_hash,
                "result must carry the requested wallet"
            );
            assert!(
                locks.is_empty(),
                "a freshly-registered wallet has no tracked asset locks"
            );
        }
        other => panic!("expected TrackedAssetLocks, got: {other:?}"),
    }

    ctx.wallet_backend()
        .expect("backend wired")
        .shutdown()
        .await;
}

/// W2 reconciliation (idempotency across the two writers): once a
/// wallet is registered, the W2 `ensure_upstream_registered` path is a
/// no-op — it never re-registers or double-watches. This is the cold-boot
/// bridge's safety property: an already-watched wallet is left untouched
/// while a missing one is filled exactly once.
///
/// The full cross-process cold-boot reload (a fresh `AppContext` over the
/// same persistor re-watching the wallet) and the live below-tip funding
/// repro both require process isolation — DET's `SpvProvider` holds a
/// strong `Arc<AppContext>`, so a second in-process context cannot open the
/// same secret-store vault. Those assertions live in the `#[ignore]`
/// backend-e2e lane (`tests/backend-e2e/wallet_reregistration.rs`), which
/// runs each context in its own workdir slot.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ensure_upstream_registered_is_noop_when_already_registered() {
    let (ctx, sender, _tmp) = offline_testnet_context();
    ctx.ensure_wallet_backend(sender)
        .await
        .expect("ensure_wallet_backend should succeed offline");
    let backend = ctx.wallet_backend().expect("backend wired");

    let seed = crate::test_support::keys::seed();
    let wallet = crate::model::wallet::Wallet::new_from_seed(seed, Network::Testnet, None, None)
        .expect("build wallet");
    let seed_hash = wallet.seed_hash();

    // W1 registers it once.
    backend
        .register_wallet_from_seed(&seed_hash, &seed, None)
        .await
        .expect("initial registration must succeed");
    assert_eq!(backend.wallet_count().await, 1);

    // W2 over the same, already-registered wallet is a no-op.
    backend
        .ensure_upstream_registered(&seed_hash, &seed)
        .await
        .expect("W2 must be a no-op, not an error, for a registered wallet");
    assert_eq!(
        backend.wallet_count().await,
        1,
        "W2 must not double-watch an already-registered wallet"
    );

    backend.shutdown().await;
}

/// Two subsystems can discover the same unregistered wallet at the same time
/// (the unlock bridge and cold-start bootstrap). They must join one keyed
/// registration flight: exactly one upstream create attempt, with success
/// observed by both callers.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_registration_of_one_wallet_is_single_flight() {
    let (ctx, sender, _tmp) = offline_testnet_context();
    ctx.ensure_wallet_backend(sender)
        .await
        .expect("ensure_wallet_backend should succeed offline");
    let backend = ctx.wallet_backend().expect("backend wired");

    let seed = crate::test_support::keys::seed();
    let wallet = crate::model::wallet::Wallet::new_from_seed(seed, Network::Testnet, None, None)
        .expect("build wallet");
    let seed_hash = wallet.seed_hash();
    backend.set_registration_test_barrier(2);

    let first = backend.ensure_upstream_registered(&seed_hash, &seed);
    let second = backend.ensure_upstream_registered(&seed_hash, &seed);
    let (first, second) = tokio::join!(first, second);

    first.expect("first caller must observe registration success");
    second.expect("second caller must observe the same registration success");
    assert_eq!(
        backend.registration_attempt_count(),
        1,
        "only the single-flight leader may call the upstream registration path",
    );
    assert_eq!(backend.wallet_count().await, 1);

    backend.shutdown().await;
}

/// A failed leader result is part of the flight too: followers must not turn
/// the same concurrent discovery into a second upstream attempt or a different
/// result.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_registration_failure_is_shared_by_the_flight() {
    let (ctx, sender, _tmp) = offline_testnet_context();
    ctx.ensure_wallet_backend(sender)
        .await
        .expect("ensure_wallet_backend should succeed offline");
    let backend = ctx.wallet_backend().expect("backend wired");

    let seed = crate::test_support::keys::seed();
    let wallet = crate::model::wallet::Wallet::new_from_seed(seed, Network::Testnet, None, None)
        .expect("build wallet");
    let seed_hash = wallet.seed_hash();
    backend.set_registration_test_barrier(2);
    backend.set_registration_test_failure(true);

    let first = backend.ensure_upstream_registered(&seed_hash, &seed);
    let second = backend.ensure_upstream_registered(&seed_hash, &seed);
    let (first, second) = tokio::join!(first, second);
    let first = first.expect_err("the injected leader failure must reach the first caller");
    let second = second.expect_err("the injected leader failure must reach the follower");

    match (&first, &second) {
        (
            TaskError::WalletRegistrationFlightFailed { source: first },
            TaskError::WalletRegistrationFlightFailed { source: second },
        ) => assert!(
            Arc::ptr_eq(first, second),
            "both callers must observe the exact shared typed failure",
        ),
        other => panic!("expected shared registration-flight errors, got {other:?}"),
    }
    assert_eq!(
        backend.registration_attempt_count(),
        1,
        "a failed flight still permits only one upstream registration attempt",
    );

    backend.shutdown().await;
}

#[test]
fn poisoned_wallet_lock_is_recovered_consistently() {
    let (ctx, _sender, _tmp) = offline_testnet_context();
    let password = Secret::new("poison-test-password");
    let mut wallet = crate::model::wallet::Wallet::new_from_seed(
        crate::test_support::keys::seed(),
        Network::Testnet,
        Some("Poisoned wallet".to_string()),
        Some(&password),
    )
    .expect("build protected wallet");
    wallet.wallet_seed.close();
    let seed_hash = wallet.seed_hash();
    let wallet = Arc::new(RwLock::new(wallet));
    ctx.wallet_context()
        .insert_test_wallet(seed_hash, Arc::clone(&wallet));

    let poison_target = Arc::clone(&wallet);
    assert!(
        std::thread::spawn(move || {
            let _guard = poison_target.write().expect("take wallet write lock");
            panic!("poison the wallet lock");
        })
        .join()
        .is_err(),
    );

    assert_eq!(ctx.locked_wallet_hashes(), vec![seed_hash]);
    assert!(ctx.open_wallets().is_empty());
    assert_eq!(
        ctx.unregistered_open_wallet_count(),
        0,
        "the recovered closed wallet is handled by the password prompt, not registration",
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unlock_seed_promotion_failure_is_returned_and_wallet_is_relocked() {
    let (ctx, sender, _tmp) = offline_testnet_context();
    let seed = crate::test_support::keys::seed();
    let password = Secret::new("correct-wallet-password");
    let wallet = crate::model::wallet::Wallet::new_from_seed(
        seed,
        Network::Testnet,
        Some("Promotion failure".to_string()),
        Some(&password),
    )
    .expect("build protected wallet");
    let (seed_hash, wallet) = ctx
        .register_wallet(wallet, &seed, WalletOrigin::Imported)
        .expect("register protected wallet");
    wallet.write_recover().wallet_seed.close();
    ctx.ensure_wallet_backend(sender)
        .await
        .expect("wire wallet backend");

    let incompatible_password =
        platform_wallet_storage::secrets::SecretString::new("different-vault-password");
    WalletSeedView::new(&ctx.secret_store())
        .set_protected(&seed_hash, &seed, &incompatible_password)
        .expect("replace current vault entry with a different password");
    wallet
        .write_recover()
        .wallet_seed
        .open("correct-wallet-password")
        .expect("legacy wallet password opens the in-memory envelope");

    let error = ctx
        .handle_wallet_unlocked(
            &wallet,
            "correct-wallet-password",
            WalletUnlockRetention::UntilAppClose,
        )
        .expect_err("failed vault promotion must be surfaced");
    assert!(
        !wallet.read_recover().is_open(),
        "a wallet whose seed did not land must return to the locked state",
    );
    assert!(
        !error.to_string().is_empty(),
        "the typed error must retain actionable Display text",
    );

    ctx.wallet_backend()
        .expect("backend wired")
        .shutdown()
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tier2_wallet_cold_boot_unlock_uses_the_real_vault_envelope() {
    use platform_wallet_storage::secrets::{
        SecretBytes, SecretStoreError, SecretString, WalletId as SecretWalletId,
    };

    let temp_dir = tempfile::tempdir().expect("tempdir");
    let seed = crate::test_support::keys::seed();
    let password_text = "correct-wallet-password";
    let password_secret = Secret::new(password_text);
    let (first_ctx, _first_sender) = offline_testnet_context_at(temp_dir.path());
    let wallet = crate::model::wallet::Wallet::new_from_seed(
        seed,
        Network::Testnet,
        Some("Cold boot Tier-2".to_string()),
        Some(&password_secret),
    )
    .expect("build protected wallet");
    let (seed_hash, _) = first_ctx
        .register_wallet(wallet, &seed, WalletOrigin::Imported)
        .expect("register protected wallet");
    let password = SecretString::new(password_text);
    WalletSeedView::new(&first_ctx.secret_store())
        .set_protected(&seed_hash, &seed, &password)
        .expect("write Tier-2 envelope");
    drop(first_ctx);

    let cold_boot_dir = tempfile::tempdir().expect("cold boot tempdir");
    copy_dir_recursive(temp_dir.path(), cold_boot_dir.path());
    let (ctx, sender) = offline_testnet_context_at(cold_boot_dir.path());
    ctx.ensure_wallet_backend(sender)
        .await
        .expect("hydrate cold-boot wallet");
    let wallet = ctx.wallet_arc(&seed_hash).expect("hydrated wallet");
    assert!(
        !wallet.read_recover().is_open(),
        "a password-protected Tier-2 wallet must cold-boot locked",
    );

    let wrong = ctx
        .handle_wallet_unlocked(
            &wallet,
            "wrong-wallet-password",
            WalletUnlockRetention::UntilAppClose,
        )
        .expect_err("wrong password must fail");
    assert!(
        matches!(
            &wrong,
            TaskError::SecretSeam { source }
                if matches!(source.as_ref(), SecretStoreError::WrongPassword)
        ),
        "wrong password must retain the WrongPassword taxonomy, got {wrong:?}",
    );
    assert!(!wallet.read_recover().is_open());

    crate::wallet_backend::SecretSeam::new(&ctx.secret_store())
        .put_secret_protected(
            &SecretWalletId::from(seed_hash),
            crate::wallet_backend::secret_access::SEED_RAW_LABEL,
            &SecretBytes::from_slice(&[0x44; 8]),
            &password,
        )
        .expect("write truncated Tier-2 plaintext fixture");
    let malformed = ctx
        .handle_wallet_unlocked(&wallet, password_text, WalletUnlockRetention::UntilAppClose)
        .expect_err("a truncated Tier-2 seed must fail");
    assert!(
        matches!(
            &malformed,
            TaskError::WalletSeedStorage { source }
                if matches!(source.as_ref(), SecretStoreError::MalformedVault)
        ),
        "a genuinely truncated Tier-2 seed must retain the Malformed taxonomy, got {malformed:?}",
    );
    assert!(!wallet.read_recover().is_open());

    WalletSeedView::new(&ctx.secret_store())
        .set_protected(&seed_hash, &seed, &password)
        .expect("restore valid Tier-2 envelope");
    ctx.handle_wallet_unlocked(&wallet, password_text, WalletUnlockRetention::UntilAppClose)
        .expect("correct password must unlock the cold-booted Tier-2 wallet");
    assert!(wallet.read_recover().is_open());

    ctx.wallet_backend()
        .expect("backend wired")
        .shutdown()
        .await;
}

/// A seed unlocked for the storage update must outlive the unlock's own
/// reconciliation subtask, because the update itself is a second consumer of it.
///
/// The unlock gesture spawns `wallet_unlock_registration` (bootstrap + identity
/// discovery) and the storage update independently re-drives
/// `bootstrap_loaded_wallets()` for the same just-unlocked wallet. Both enter the
/// seed scope; neither ordering is guaranteed. When the subtask owned the seed's
/// lifetime outright, finishing first evicted the seed, and the update's pass
/// cache-missed into a background passphrase prompt for a wallet the user had
/// just unlocked — which, if the user ticked "keep unlocked" on that second
/// prompt, also silently restored the session-long retention the migration
/// prompt deliberately withholds.
///
/// Here the unlock subtask is driven to completion *first* (the losing
/// interleaving), and only then does the update's pass run: it must resolve the
/// seed from the session cache, prompting nobody. Releasing the run's lease
/// afterwards must still forget the seed — the unlock does not outlive the update.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn storage_update_seed_outlives_the_unlock_subtask_that_promoted_it() {
    use crate::wallet_backend::SecretScope;
    use crate::wallet_backend::secret_prompt::test_support::{ScriptedAnswer, TestPrompt};
    use platform_wallet_storage::secrets::SecretString;

    let temp_dir = tempfile::tempdir().expect("tempdir");
    let seed = crate::test_support::keys::seed();
    let password_text = "storage-update-password";
    let password_secret = Secret::new(password_text);
    let (first_ctx, _first_sender) = offline_testnet_context_at(temp_dir.path());
    let wallet = crate::model::wallet::Wallet::new_from_seed(
        seed,
        Network::Testnet,
        Some("Storage update".to_string()),
        Some(&password_secret),
    )
    .expect("build protected wallet");
    let (seed_hash, _) = first_ctx
        .register_wallet(wallet, &seed, WalletOrigin::Imported)
        .expect("register protected wallet");
    let password = SecretString::new(password_text);
    WalletSeedView::new(&first_ctx.secret_store())
        .set_protected(&seed_hash, &seed, &password)
        .expect("write Tier-2 envelope");
    drop(first_ctx);

    // Cold boot: the protected wallet hydrates locked, exactly as it does on the
    // launch that runs the storage update.
    let cold_boot_dir = tempfile::tempdir().expect("cold boot tempdir");
    copy_dir_recursive(temp_dir.path(), cold_boot_dir.path());
    let (ctx, sender) = offline_testnet_context_at(cold_boot_dir.path());

    // A prompt scripted to cancel: any background re-prompt is recorded and then
    // declined, so the test fails on the `ask_count` assertion rather than
    // deadlocking or panicking deep inside the chokepoint.
    let prompt = Arc::new(TestPrompt::new([ScriptedAnswer::Cancel]));
    ctx.install_secret_prompt(Arc::clone(&prompt) as Arc<dyn crate::wallet_backend::SecretPrompt>);

    ctx.ensure_wallet_backend(sender)
        .await
        .expect("hydrate cold-boot wallet");
    let backend = ctx.wallet_backend().expect("backend wired");
    let wallet = ctx.wallet_arc(&seed_hash).expect("hydrated wallet");
    assert!(
        !wallet.read_recover().is_open(),
        "precondition: a password-protected wallet cold-boots locked",
    );

    // The storage update's password prompt, as the popup submits it.
    ctx.handle_wallet_unlocked(
        &wallet,
        password_text,
        WalletUnlockRetention::UntilStorageUpdateComplete,
    )
    .expect("the correct password must unlock the wallet");

    // Let the unlock's reconciliation subtask reach its own seed scope (it
    // registers the wallet upstream from inside it), then join it to completion:
    // the point at which it drops its claim on the seed.
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(30);
    while !backend.is_wallet_registered(&seed_hash) {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the unlock subtask must register the wallet upstream from the promoted seed",
        );
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    let _ = ctx.subtasks.shutdown_async().await;

    let scope = SecretScope::HdSeed { seed_hash };
    assert!(
        backend.secret_access().can_resolve_without_prompt(&scope),
        "the storage update still needs this seed: the unlock subtask must not have forgotten it",
    );

    // The storage update's own pass over the just-unlocked wallet.
    ctx.bootstrap_loaded_wallets().await;
    assert_eq!(
        prompt.ask_count(),
        0,
        "the storage update must resolve the seed it just prompted for from the session cache",
    );

    // The run ends: its claim on the seed goes with it.
    ctx.migration_status().release_seed_leases();
    assert!(
        !backend.secret_access().can_resolve_without_prompt(&scope),
        "a storage-update unlock must not outlive the storage update",
    );

    backend.shutdown().await;
}

/// Cold-boot lockout regression, at the gesture the owner actually performs:
/// submitting the correct password to the unlock popup.
///
/// A Tier-2 wallet hydrates carrying a secret-free placeholder envelope, so a
/// popup that pre-checks the password against the in-memory wallet model reads
/// that placeholder, reports the wallet as damaged, and locks the owner out of
/// their funds with the CORRECT password. The popup must verify only through
/// the secret chokepoint, which reads the real stored envelope.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tier2_cold_boot_unlock_popup_accepts_the_correct_password() {
    use crate::ui::components::wallet_unlock_popup::{
        UnlockInteraction, UnlockMode, WalletUnlockPopup,
    };
    use platform_wallet_storage::secrets::SecretString;

    let temp_dir = tempfile::tempdir().expect("tempdir");
    let seed = crate::test_support::keys::seed();
    let password_text = "correct-wallet-password";
    let password_secret = Secret::new(password_text);
    let (first_ctx, _first_sender) = offline_testnet_context_at(temp_dir.path());
    let wallet = crate::model::wallet::Wallet::new_from_seed(
        seed,
        Network::Testnet,
        Some("Cold boot popup".to_string()),
        Some(&password_secret),
    )
    .expect("build protected wallet");
    let (seed_hash, _) = first_ctx
        .register_wallet(wallet, &seed, WalletOrigin::Imported)
        .expect("register protected wallet");
    WalletSeedView::new(&first_ctx.secret_store())
        .set_protected(&seed_hash, &seed, &SecretString::new(password_text))
        .expect("write Tier-2 envelope");
    drop(first_ctx);

    let cold_boot_dir = tempfile::tempdir().expect("cold boot tempdir");
    copy_dir_recursive(temp_dir.path(), cold_boot_dir.path());
    let (ctx, sender) = offline_testnet_context_at(cold_boot_dir.path());
    ctx.ensure_wallet_backend(sender)
        .await
        .expect("hydrate cold-boot wallet");
    let wallet = ctx.wallet_arc(&seed_hash).expect("hydrated wallet");
    assert!(
        !wallet.read_recover().is_open(),
        "a password-protected Tier-2 wallet must cold-boot locked",
    );

    let mut popup = WalletUnlockPopup::new();
    popup.open();

    // Acceptance is earned, not blanket: a wrong password still keeps it shut.
    assert_eq!(
        UnlockInteraction::Pending,
        popup.submit_passphrase(&ctx, &wallet, "wrong-wallet-password", UnlockMode::Standard),
        "a wrong password must not unlock a cold-booted Tier-2 wallet",
    );
    assert!(!wallet.read_recover().is_open());

    assert_eq!(
        UnlockInteraction::Unlocked,
        popup.submit_passphrase(&ctx, &wallet, password_text, UnlockMode::Standard),
        "the correct password must unlock a cold-booted Tier-2 wallet through the popup",
    );
    assert!(wallet.read_recover().is_open());

    ctx.wallet_backend()
        .expect("backend wired")
        .shutdown()
        .await;
}

/// Root-cause regression: `register_wallet` persists the
/// seed-envelope sidecar **before** the wallet backend is wired.
///
/// This is the exact ordering the backend-e2e harness uses — register the
/// framework wallet first, wire the backend second. The pre-fix bug was that
/// `write_wallet_sidecars` required `self.wallet_backend()`, so the envelope
/// was never written and the W2 cold-boot bridge could not find a seed to
/// register from. With the vault handle owned by `AppContext`, the write
/// succeeds regardless of wiring order. Reading the envelope back through the
/// shared handle is the assertion that would have failed before the fix.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn register_wallet_persists_seed_envelope_before_backend_wired() {
    let (ctx, _sender, _tmp) = offline_testnet_context();

    assert!(
        ctx.wallet_backend().is_err(),
        "precondition: the backend must be unwired so we exercise the pre-wire path"
    );

    let seed = crate::test_support::keys::seed();
    let wallet = crate::model::wallet::Wallet::new_from_seed(
        seed,
        Network::Testnet,
        Some("pre-wire".to_string()),
        None,
    )
    .expect("build no-password wallet");
    let (seed_hash, _wallet_arc) = ctx
        .register_wallet(wallet, &seed, WalletOrigin::Imported)
        .expect("register wallet before the backend is wired");

    // A no-password wallet persists the RAW seed via the seam (no legacy
    // envelope), and the xpub rides in the WalletMeta sidecar.
    let raw = WalletSeedView::new(&ctx.secret_store())
        .get_raw(&seed_hash)
        .expect("vault read must not error")
        .expect("the raw seed must be persisted at register time, even unwired");
    assert_eq!(
        &*raw, &seed,
        "persisted raw seed must equal the wallet seed"
    );
    assert!(
        WalletSeedView::new(&ctx.secret_store())
            .legacy_envelope_get(&seed_hash)
            .unwrap()
            .is_none(),
        "no legacy envelope is written for a no-password wallet"
    );
    let meta = WalletMetaView::new(&ctx.app_kv())
        .get(Network::Testnet, &seed_hash)
        .expect("wallet-meta sidecar persisted at register time");
    assert!(!meta.uses_password, "no-password wallet meta flag");
    assert_eq!(
        meta.xpub_encoded,
        ctx.wallet_context()
            .wallets()
            .get(&seed_hash)
            .unwrap()
            .read()
            .unwrap()
            .master_bip44_ecdsa_extended_public_key
            .encode()
            .to_vec(),
        "the persisted xpub must match the registered wallet's BIP44 account xpub"
    );
}

/// End-to-end on the harness ordering: a wallet registered
/// **before** the backend is wired is registered with the upstream SPV
/// manager once the backend comes up — the W2 cold-boot bridge fires from
/// the seed envelope persisted at register time.
///
/// This is the in-process half of the live repro: it proves the chain from
/// the persisted envelope through `bootstrap_loaded_wallets` →
/// `bootstrap_wallet_addresses_jit` → `ensure_upstream_registered` without a
/// launch-time prompt (the wallet is unprotected, so the chokepoint's
/// no-passphrase fast-path resolves the seed). The funded below-tip balance
/// assertion needs a live testnet and lives in the `#[ignore]` backend-e2e
/// lane.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn wallet_registered_before_wiring_is_upstream_registered_on_cold_boot() {
    let (ctx, sender, _tmp) = offline_testnet_context();

    let seed = crate::test_support::keys::seed();
    let wallet = crate::model::wallet::Wallet::new_from_seed(
        seed,
        Network::Testnet,
        Some("cold-boot-bridge".to_string()),
        None,
    )
    .expect("build no-password wallet");
    let (seed_hash, _wallet_arc) = ctx
        .register_wallet(wallet, &seed, WalletOrigin::Imported)
        .expect("register wallet before wiring");

    // Wiring runs hydration + the cold-boot bootstrap, which drives the W2
    // bridge from the now-persisted seed envelope.
    ctx.ensure_wallet_backend(sender)
        .await
        .expect("ensure_wallet_backend should succeed offline");
    let backend = ctx.wallet_backend().expect("backend wired");

    assert!(
        backend.is_wallet_registered(&seed_hash),
        "the wallet must be upstream-registered by the W2 bridge after wiring"
    );
    assert_eq!(
        backend.wallet_count().await,
        1,
        "exactly one wallet must be watched after the cold-boot bridge runs"
    );

    backend.shutdown().await;
}

/// `unregistered_open_wallet_count` must count a wallet whose
/// `RwLock` is poisoned, so a prior panic can never let a premature
/// "completed" sentinel through. The previous implementation counted over
/// the `open_wallets()` snapshot, which drops a poisoned-lock wallet
/// (`read().ok()...unwrap_or(false)`) before the fail-safe could see it —
/// that version returns 0 here and fails this test.
#[tokio::test]
async fn unregistered_count_fails_safe_on_poisoned_wallet_lock() {
    let (ctx, _sender, _tmp) = offline_testnet_context();

    // One wallet, inserted straight into the map (no backend wired).
    let wallet = crate::model::wallet::Wallet::new_from_seed(
        crate::test_support::keys::seed(),
        Network::Testnet,
        None,
        None,
    )
    .expect("build wallet");
    let seed_hash = wallet.seed_hash();
    let arc = Arc::new(std::sync::RwLock::new(wallet));
    ctx.wallet_context()
        .insert_test_wallet(seed_hash, Arc::clone(&arc));

    // Poison the wallet's lock by panicking while holding its write guard.
    let poisoner = Arc::clone(&arc);
    let _ = std::thread::spawn(move || {
        let _guard = poisoner.write().expect("acquire write lock");
        panic!("intentional poison for the fail-safe test");
    })
    .join();
    assert!(
        arc.read().is_err(),
        "precondition: the wallet lock must be poisoned",
    );

    assert_eq!(
        ctx.unregistered_open_wallet_count(),
        1,
        "a poisoned wallet lock must fail safe (counted), not be silently dropped",
    );
}

/// Fresh-install regression: on a truly-fresh install the real
/// `Database::initialize` path gates the legacy `wallet`/`wallet_addresses`
/// tables OUT, so `register_wallet` must not depend on them. The pre-fix
/// `store_wallet_with_addresses` ran an unguarded `INSERT INTO wallet` that
/// failed with `no such table: wallet`, so `register_wallet` returned `Err`
/// before any in-memory registration — fresh installs could never create or
/// import a wallet. This drives the exact production path and asserts success
/// plus in-memory registration.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn register_wallet_succeeds_on_fresh_install_without_legacy_tables() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let (ctx, _sender) = offline_testnet_context_fresh_init(temp_dir.path());

    // Precondition: the fresh-install schema must NOT carry the legacy
    // wallet table — this is the state that exposed the bug. Querying it
    // surfaces sqlite's "no such table: wallet" error.
    let probe = ctx.db.get_wallets(&Network::Testnet);
    assert!(
        probe.is_err(),
        "precondition: fresh install must not create the legacy `wallet` table"
    );

    let seed = crate::test_support::keys::seed();
    let wallet = crate::model::wallet::Wallet::new_from_seed(
        seed,
        Network::Testnet,
        Some("fresh-install".to_string()),
        None,
    )
    .expect("build no-password wallet");
    let seed_hash = wallet.seed_hash();

    let (returned_hash, _wallet_arc) = ctx
        .register_wallet(wallet, &seed, WalletOrigin::Fresh)
        .expect("register_wallet must succeed on a fresh install");
    assert_eq!(returned_hash, seed_hash);

    assert!(
        ctx.wallet_context().contains_hd(&seed_hash),
        "the wallet must be registered in-memory after register_wallet"
    );
    assert!(
        ctx.has_wallet.load(Ordering::Relaxed),
        "the has_wallet flag must flip true after a successful registration"
    );
}

/// Removing a wallet wipes its secret-bearing state: the encrypted
/// seed-envelope vault entry. Orchard state lives in the upstream
/// coordinator and is detached on removal.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn remove_wallet_wipes_seed_envelope() {
    let (ctx, sender, _tmp) = offline_testnet_context();
    ctx.ensure_wallet_backend(sender)
        .await
        .expect("ensure_wallet_backend should succeed offline");

    let seed = crate::test_support::keys::seed();
    let wallet = crate::model::wallet::Wallet::new_from_seed(seed, Network::Testnet, None, None)
        .expect("build wallet");
    let seed_hash = wallet.seed_hash();
    ctx.register_wallet(wallet, &seed, WalletOrigin::Fresh)
        .expect("register wallet");

    let backend = ctx.wallet_backend().expect("backend wired");

    // Precondition: the raw seed is present (no-password wallet stores raw).
    assert!(
        WalletSeedView::new(&ctx.secret_store())
            .get_raw(&seed_hash)
            .expect("vault read")
            .is_some(),
        "precondition: the raw seed must exist before removal"
    );

    ctx.remove_wallet(&seed_hash).expect("remove wallet");

    // The seed (the JIT decrypt source) is gone in BOTH forms.
    let store = ctx.secret_store();
    let view = WalletSeedView::new(&store);
    assert!(
        view.get_raw(&seed_hash)
            .expect("raw read after removal")
            .is_none(),
        "the raw seed must be deleted from the vault on removal"
    );
    assert!(
        view.legacy_envelope_get(&seed_hash)
            .expect("legacy read after removal")
            .is_none(),
        "any legacy envelope must also be gone on removal"
    );

    backend.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn remove_wallet_warns_when_local_secret_wipe_fails() {
    let (ctx, sender, _tmp) = offline_testnet_context();
    ctx.ensure_wallet_backend(sender)
        .await
        .expect("ensure_wallet_backend should succeed offline");

    let seed = crate::test_support::keys::seed();
    let wallet = crate::model::wallet::Wallet::new_from_seed(seed, Network::Testnet, None, None)
        .expect("build wallet");
    let seed_hash = wallet.seed_hash();
    ctx.register_wallet(wallet, &seed, WalletOrigin::Fresh)
        .expect("register wallet");

    let backend = ctx.wallet_backend().expect("backend wired");
    backend.set_forget_wallet_local_state_test_failure(true);
    crate::ui::components::MessageBanner::clear_all_global(ctx.egui_ctx());

    ctx.remove_wallet(&seed_hash).expect("remove wallet");
    assert!(ctx.wallet_context().wallet(&seed_hash).is_err());
    assert!(ctx.wallet_context().hd_metadata(&seed_hash).is_none());
    assert!(ctx.wallet_context().hd_prompt(&seed_hash).alias.is_none());

    assert!(
        crate::ui::components::MessageBanner::has_global(ctx.egui_ctx()),
        "a local secret-wipe failure must raise a user-visible warning"
    );

    let _ = ctx.subtasks.shutdown_async().await;
    backend.shutdown().await;
}

/// Removing a wallet drives upstream's native viewing-key cascade.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn remove_wallet_reaps_persisted_shielded_viewing_keys() {
    let _guard = backend_reopen_lock().await;
    let source_dir = tempfile::tempdir().expect("source tempdir");
    let seed = crate::test_support::keys::seed();
    let wallet = crate::model::wallet::Wallet::new_from_seed(seed, Network::Testnet, None, None)
        .expect("build wallet");
    let seed_hash = wallet.seed_hash();
    let (ctx, sender) = offline_testnet_context_at(source_dir.path());

    ctx.register_wallet(wallet, &seed, WalletOrigin::Fresh)
        .expect("register wallet");
    ctx.ensure_wallet_backend(sender)
        .await
        .expect("wire wallet backend");
    let backend = ctx.wallet_backend().expect("backend wired");
    backend
        .register_wallet_from_seed(&seed_hash, &seed, Some(0))
        .await
        .expect("persist upstream wallet");
    backend
        .ensure_shielded_bound(&seed_hash, &seed)
        .await
        .expect("persist wallet viewing key");
    let wallet_id = backend
        .registered_wallet_id(&seed_hash)
        .expect("registered upstream wallet id");
    let persister_path = wallet_database_path(source_dir.path(), Network::Testnet);
    let count_viewing_keys = || {
        rusqlite::Connection::open_with_flags(
            &persister_path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .expect("open persister inspection connection")
        .query_row(
            "SELECT COUNT(*) FROM shielded_viewing_keys WHERE wallet_id = ?1",
            [wallet_id.as_slice()],
            |row| row.get::<_, i64>(0),
        )
        .expect("count persisted viewing keys")
    };
    assert_eq!(count_viewing_keys(), 1, "precondition: native FVK row");

    ctx.remove_wallet(&seed_hash).expect("remove wallet");
    let _ = ctx.subtasks.shutdown_async().await;

    assert_eq!(
        count_viewing_keys(),
        0,
        "upstream deletion must cascade to the native FVK row"
    );
    assert!(
        !platform_wallet_storage::default_auto_backup_dir(&persister_path).exists(),
        "explicit wallet removal must not create an automatic backup"
    );
    backend.shutdown().await;
}

/// A failed upstream delete must keep the native FVK row and warn the user
/// that wallet data may remain on disk.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn remove_wallet_warns_when_persisted_shielded_viewing_key_delete_fails() {
    let _guard = backend_reopen_lock().await;
    let source_dir = tempfile::tempdir().expect("source tempdir");
    let seed = crate::test_support::keys::seed();
    let wallet = crate::model::wallet::Wallet::new_from_seed(seed, Network::Testnet, None, None)
        .expect("build wallet");
    let seed_hash = wallet.seed_hash();
    let (ctx, sender) = offline_testnet_context_at(source_dir.path());

    ctx.register_wallet(wallet, &seed, WalletOrigin::Fresh)
        .expect("register wallet");
    ctx.ensure_wallet_backend(sender)
        .await
        .expect("wire wallet backend");
    let backend = ctx.wallet_backend().expect("backend wired");
    backend
        .register_wallet_from_seed(&seed_hash, &seed, Some(0))
        .await
        .expect("persist upstream wallet");
    backend
        .ensure_shielded_bound(&seed_hash, &seed)
        .await
        .expect("persist wallet viewing key");
    let wallet_id = backend
        .registered_wallet_id(&seed_hash)
        .expect("registered upstream wallet id");
    let persister_path = wallet_database_path(source_dir.path(), Network::Testnet);
    let connection =
        rusqlite::Connection::open(&persister_path).expect("open persister fault injector");
    connection
        .execute_batch(
            "CREATE TRIGGER fail_wallet_delete \
             BEFORE DELETE ON wallets \
             BEGIN \
                 SELECT RAISE(ABORT, 'forced wallet delete failure'); \
             END;",
        )
        .expect("install wallet-delete failure trigger");
    crate::ui::components::MessageBanner::clear_all_global(ctx.egui_ctx());

    ctx.remove_wallet(&seed_hash).expect("remove DET wallet");
    let _ = ctx.subtasks.shutdown_async().await;

    let viewing_key_count = connection
        .query_row(
            "SELECT COUNT(*) FROM shielded_viewing_keys WHERE wallet_id = ?1",
            [wallet_id.as_slice()],
            |row| row.get::<_, i64>(0),
        )
        .expect("count retained viewing keys");
    assert_eq!(
        viewing_key_count, 1,
        "the failed wallet delete must leave its cascaded FVK row in place"
    );
    assert!(
        crate::ui::components::MessageBanner::has_global(ctx.egui_ctx()),
        "the asynchronous deletion failure must raise a user-visible warning"
    );

    backend.shutdown().await;
}

/// The receive-address snapshot is empty until a bind publishes into it, so a
/// wallet that is locked or not yet bound reports `None` and the Shielded tab
/// falls back to its "not ready yet" copy instead of rendering a wrong address.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shielded_receive_address_is_none_before_bind() {
    let (ctx, sender, _tmp) = offline_testnet_context();
    ctx.ensure_wallet_backend(sender)
        .await
        .expect("ensure_wallet_backend should succeed offline");

    let seed = crate::test_support::keys::seed();
    let wallet = crate::model::wallet::Wallet::new_from_seed(seed, Network::Testnet, None, None)
        .expect("build wallet");
    let seed_hash = wallet.seed_hash();
    let backend = ctx.wallet_backend().expect("backend wired");

    assert_eq!(
        ctx.shielded_receive_address(&seed_hash),
        None,
        "an unregistered, unbound wallet must not surface any receive address"
    );

    backend.shutdown().await;
}

/// The published receive address is the Orchard **account-0 external** address
/// of the wallet's own seed — the exact key material `bind_shielded` hands the
/// coordinator to scan with, and the only account DET's spend path can spend
/// from.
///
/// This is the funds-safety contract of the whole bridge: we assert the cached
/// string against an independently ZIP-32-derived expectation, so a future
/// change that publishes some *other* account, scope, or diversifier — an
/// address the wallet could be paid at but never detect or spend — fails here
/// rather than silently costing a user their money.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cache_shielded_receive_address_publishes_bound_account_zero_address() {
    let (ctx, sender, _tmp) = offline_testnet_context();

    let seed = crate::test_support::keys::seed();
    let wallet = crate::model::wallet::Wallet::new_from_seed(seed, Network::Testnet, None, None)
        .expect("build wallet");
    let seed_hash = wallet.seed_hash();
    // Register BEFORE wiring the backend: with no backend yet,
    // `register_wallet_upstream` finds none and skips the fire-and-forget
    // `wallet_upstream_registration` subtask. Wiring first would spawn that
    // subtask, which then races the explicit `ensure_upstream_registered`
    // below — both call `create_wallet_from_seed_bytes`, the loser sees
    // `WalletAlreadyExists` then `get_wallet` returns `None` in the insert gap
    // → `WalletNotFound` (reliably under CI load). This ordering makes
    // `ensure_upstream_registered` the single upstream writer.
    ctx.register_wallet(wallet, &seed, WalletOrigin::Fresh)
        .expect("register wallet");

    ctx.ensure_wallet_backend(sender)
        .await
        .expect("ensure_wallet_backend should succeed offline");

    let backend = ctx.wallet_backend().expect("backend wired");
    // Mirror `bootstrap_wallet_addresses_jit`'s ordering: a wallet must be
    // registered upstream before its Orchard keys can bind.
    backend
        .ensure_upstream_registered(&seed_hash, &seed)
        .await
        .expect("register wallet upstream");
    backend
        .ensure_shielded_bound(&seed_hash, &seed)
        .await
        .expect("bind Orchard keys offline");
    assert!(
        backend
            .bind_shielded_from_persisted_for_test(&seed_hash)
            .await
            .expect("restore the viewing key through upstream persistence"),
        "the seed-backed bind must persist a restorable viewing key"
    );

    ctx.cache_shielded_receive_address(&backend, &seed_hash)
        .await;

    let expected_raw =
        platform_wallet::wallet::shielded::OrchardKeySet::from_seed(&seed, Network::Testnet, 0)
            .expect("ZIP-32 derivation")
            .address_at(0)
            .to_raw_address_bytes();
    let expected = crate::model::address::encode_shielded_address(&expected_raw, Network::Testnet)
        .expect("encode expected address");

    assert_eq!(
        ctx.shielded_receive_address(&seed_hash),
        Some(expected),
        "the receive address must be account 0's external address, derived from the bound keys"
    );

    backend.shutdown().await;
}

/// Removing a wallet evicts its shielded receive address. The seed hash is
/// deterministic, so without eviction a re-import of the same phrase — or any
/// later read — could surface a removed wallet's address as a live payment
/// destination.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn remove_wallet_evicts_shielded_receive_address() {
    let (ctx, sender, _tmp) = offline_testnet_context();

    let seed = crate::test_support::keys::seed();
    let wallet = crate::model::wallet::Wallet::new_from_seed(seed, Network::Testnet, None, None)
        .expect("build wallet");
    let seed_hash = wallet.seed_hash();
    // Register BEFORE wiring the backend so `register_wallet_upstream` skips the
    // fire-and-forget `wallet_upstream_registration` subtask; otherwise it races
    // the explicit `ensure_upstream_registered` below (both call
    // `create_wallet_from_seed_bytes`; the loser hits `WalletAlreadyExists` then
    // a `None` `get_wallet` in the insert gap → `WalletNotFound` under CI load).
    ctx.register_wallet(wallet, &seed, WalletOrigin::Fresh)
        .expect("register wallet");

    ctx.ensure_wallet_backend(sender)
        .await
        .expect("ensure_wallet_backend should succeed offline");

    let backend = ctx.wallet_backend().expect("backend wired");
    // Mirror `bootstrap_wallet_addresses_jit`'s ordering: a wallet must be
    // registered upstream before its Orchard keys can bind.
    backend
        .ensure_upstream_registered(&seed_hash, &seed)
        .await
        .expect("register wallet upstream");
    backend
        .ensure_shielded_bound(&seed_hash, &seed)
        .await
        .expect("bind Orchard keys offline");
    ctx.cache_shielded_receive_address(&backend, &seed_hash)
        .await;
    assert!(
        ctx.shielded_receive_address(&seed_hash).is_some(),
        "precondition: the address must be published before removal"
    );

    ctx.remove_wallet(&seed_hash).expect("remove wallet");

    assert_eq!(
        ctx.shielded_receive_address(&seed_hash),
        None,
        "the receive address must be evicted on wallet removal"
    );

    backend.shutdown().await;
}

/// Removing a wallet evicts its shielded balance snapshot from
/// `AppContext::shielded_balances`. The seed hash is deterministic from the
/// seed, so without eviction a re-import of the same recovery phrase would
/// surface the removed wallet's stale shielded balance until the next sync
/// overwrote it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn remove_wallet_evicts_shielded_balance_snapshot() {
    let (ctx, sender, _tmp) = offline_testnet_context();
    ctx.ensure_wallet_backend(sender)
        .await
        .expect("ensure_wallet_backend should succeed offline");

    let seed = crate::test_support::keys::seed();
    let wallet = crate::model::wallet::Wallet::new_from_seed(seed, Network::Testnet, None, None)
        .expect("build wallet");
    let seed_hash = wallet.seed_hash();
    ctx.register_wallet(wallet, &seed, WalletOrigin::Fresh)
        .expect("register wallet");

    let backend = ctx.wallet_backend().expect("backend wired");

    // Seed a snapshot entry as the sync-completed push writer would.
    ctx.shielded_balances
        .lock()
        .expect("lock shielded_balances")
        .insert(seed_hash, 123_456);
    assert_eq!(
        ctx.shielded_balance_credits(&seed_hash),
        123_456,
        "precondition: the snapshot entry must exist before removal"
    );

    ctx.remove_wallet(&seed_hash).expect("remove wallet");

    assert!(
        ctx.shielded_balances
            .lock()
            .expect("lock shielded_balances")
            .get(&seed_hash)
            .is_none(),
        "the shielded balance snapshot must be evicted on removal"
    );

    backend.shutdown().await;
}

/// F17/F20 (fresh-install regression): removing a wallet must still wipe
/// its secret-bearing state on a truly-fresh install where the legacy
/// `wallet`/`wallet_addresses`/`utxos` tables are gated OUT of the schema.
///
/// The sibling `remove_wallet_wipes_seed_envelope` builds its context with
/// `create_tables(true)`, which force-creates those legacy tables and masks the
/// fresh-install shape. Removal now operates only on current stores, so it must
/// succeed without consulting or changing any pre-update table.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn remove_wallet_wipes_secrets_on_fresh_install_without_legacy_tables() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let (ctx, sender) = offline_testnet_context_fresh_init(temp_dir.path());

    // Precondition: the fresh-install schema must NOT carry the legacy
    // `wallet_addresses` table — querying it surfaces sqlite's
    // "no such table: wallet" error from `get_wallets`. This is the state
    // that current-store removal must handle without consulting legacy state.
    assert!(
        ctx.db.get_wallets(&Network::Testnet).is_err(),
        "precondition: fresh install must not create the legacy wallet tables"
    );

    ctx.ensure_wallet_backend(sender)
        .await
        .expect("ensure_wallet_backend should succeed offline");

    let seed = crate::test_support::keys::seed();
    let wallet = crate::model::wallet::Wallet::new_from_seed(seed, Network::Testnet, None, None)
        .expect("build wallet");
    let seed_hash = wallet.seed_hash();
    ctx.register_wallet(wallet, &seed, WalletOrigin::Fresh)
        .expect("register wallet");

    let backend = ctx.wallet_backend().expect("backend wired");

    // Precondition: the raw seed exists.
    assert!(
        WalletSeedView::new(&ctx.secret_store())
            .get_raw(&seed_hash)
            .expect("vault read")
            .is_some(),
        "precondition: the raw seed must exist before removal"
    );

    ctx.remove_wallet(&seed_hash)
        .expect("remove_wallet must succeed on a fresh install");

    let store = ctx.secret_store();
    let view = WalletSeedView::new(&store);
    assert!(
        view.get_raw(&seed_hash)
            .expect("raw read after removal")
            .is_none(),
        "the raw seed must be deleted from the vault on a fresh install"
    );
    assert!(
        view.legacy_envelope_get(&seed_hash)
            .expect("legacy read after removal")
            .is_none(),
        "no legacy envelope must survive removal on a fresh install"
    );

    backend.shutdown().await;
}

/// F60 — "delete all local data" must leave no wallet recoverable: the
/// wallet-meta sidecar (which the cold-boot picker reads) and the
/// seed-envelope vault (which holds the encrypted seed) must both be
/// empty. Before the fix, `clear_network_database` cleared only legacy
/// data.db + the in-memory maps, so wallets rehydrated on next launch and
/// encrypted seeds persisted.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn clear_network_database_wipes_wallet_meta_and_seed_envelope() {
    use crate::backend_task::BackendTaskSuccessResult;
    use crate::backend_task::system_task::SystemTask;

    let (ctx, sender, _tmp) = offline_testnet_context();
    ctx.ensure_wallet_backend(sender.clone())
        .await
        .expect("ensure_wallet_backend should succeed offline");

    let seed = crate::test_support::keys::seed();
    let wallet = crate::model::wallet::Wallet::new_from_seed(seed, Network::Testnet, None, None)
        .expect("build wallet");
    let seed_hash = wallet.seed_hash();
    ctx.register_wallet(wallet, &seed, WalletOrigin::Fresh)
        .expect("register wallet");
    // Wait for the background upstream-registration subtask to release its
    // Clear Database admission before clearing.
    let _ = ctx.subtasks.shutdown_async().await;

    // Preconditions: both the meta sidecar and the seed envelope exist.
    assert!(
        WalletMetaView::new(&ctx.app_kv())
            .get(Network::Testnet, &seed_hash)
            .is_some(),
        "precondition: wallet-meta sidecar must exist before clear"
    );
    assert!(
        WalletSeedView::new(&ctx.secret_store())
            .get_raw(&seed_hash)
            .expect("vault read")
            .is_some(),
        "precondition: raw seed must exist before clear"
    );

    let result = ctx
        .run_system_task(SystemTask::ClearNetworkDatabase, sender)
        .await
        .expect("clear_network_database should succeed");
    assert!(
        matches!(
            result,
            BackendTaskSuccessResult::NetworkDatabaseCleared {
                network: Network::Testnet
            }
        ),
        "clear completion must identify the network that was erased"
    );

    // The wallet must not rehydrate: its meta and seed (both forms) are gone.
    assert!(
        WalletMetaView::new(&ctx.app_kv())
            .get(Network::Testnet, &seed_hash)
            .is_none(),
        "wallet-meta sidecar must be empty after clear (no rehydration)"
    );
    let store = ctx.secret_store();
    let view = WalletSeedView::new(&store);
    assert!(
        view.get_raw(&seed_hash)
            .expect("raw read after clear")
            .is_none(),
        "raw seed must be deleted from the vault after clear"
    );
    assert!(
        view.legacy_envelope_get(&seed_hash)
            .expect("legacy read after clear")
            .is_none(),
        "no legacy envelope must survive clear"
    );
    assert!(
        !ctx.wallet_context().has_hd_wallets(),
        "the wallet context must hold no HD wallets after clear"
    );

    ctx.wallet_backend()
        .expect("backend wired")
        .shutdown()
        .await;
}

/// A warm that writes a wallet's auth-pubkey cache after the clear deleted it,
/// while the wallet is still loaded, must not leave the entry behind: the clear
/// deletes the caches again once the wallets are unloaded.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn clear_network_database_removes_an_auth_pubkey_cache_rewritten_mid_clear() {
    use crate::backend_task::system_task::SystemTask;
    use dash_sdk::dpp::dashcore::PublicKey;
    use secp256k1::SecretKey;

    let (ctx, sender, _tmp) = offline_testnet_context();
    ctx.ensure_wallet_backend(sender.clone())
        .await
        .expect("ensure_wallet_backend should succeed offline");
    let seed = crate::test_support::keys::seed();
    let wallet = crate::model::wallet::Wallet::new_from_seed(seed, Network::Testnet, None, None)
        .expect("build wallet");
    let seed_hash = wallet.seed_hash();
    ctx.register_wallet(wallet, &seed, WalletOrigin::Fresh)
        .expect("register wallet");
    // Wait for the background upstream-registration subtask to release its
    // Clear Database admission before clearing.
    let _ = ctx.subtasks.shutdown_async().await;

    let backend = ctx.wallet_backend().expect("backend wired");
    let late_writer = Arc::clone(&backend);
    backend.set_after_forget_all_test_hook(move || {
        let key = PublicKey::new(
            SecretKey::from_secret_bytes(crate::test_support::keys::secret_bytes())
                .expect("valid secret key")
                .public_key(),
        );
        late_writer
            .auth_pubkey_cache()
            .update(Network::Testnet, &seed_hash, |cache| {
                cache.insert(Network::Testnet, 0, 0, &key)
            })
            .expect("late warm write");
        assert!(
            !late_writer
                .auth_pubkey_cache()
                .get(Network::Testnet, &seed_hash)
                .is_empty(),
            "precondition: the late write lands while the wallet is loaded"
        );
    });

    ctx.run_system_task(SystemTask::ClearNetworkDatabase, sender)
        .await
        .expect("clear_network_database should succeed");

    assert!(
        backend
            .auth_pubkey_cache()
            .get(Network::Testnet, &seed_hash)
            .is_empty(),
        "no auth-pubkey cache entry may survive the clear"
    );
    backend.shutdown().await;
}

/// "Delete all local data" must also wipe every local identity's private keys.
/// Identity keys are Tier-1 keyless (plaintext-recoverable) and include
/// masternode voting/owner/payout keys, so a clear that skipped them would
/// leave fund-control keys recoverable on disk after the user asked to erase.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn clear_network_database_wipes_local_identity_private_keys() {
    use crate::model::qualified_identity::encrypted_key_storage::{KeyStorage, PrivateKeyData};
    use crate::model::qualified_identity::qualified_identity_public_key::QualifiedIdentityPublicKey;
    use crate::model::qualified_identity::{
        IdentityStatus, IdentityType, PrivateKeyTarget, QualifiedIdentity,
    };
    use crate::wallet_backend::IdentityKeyView;
    use dash_sdk::dpp::identity::Identity;
    use dash_sdk::dpp::identity::identity_public_key::accessors::v0::IdentityPublicKeyGettersV0;
    use dash_sdk::dpp::version::PlatformVersion;
    use dash_sdk::platform::{Identifier, IdentityPublicKey};
    use std::collections::BTreeMap;

    let (ctx, sender, _tmp) = offline_testnet_context();
    ctx.ensure_wallet_backend(sender)
        .await
        .expect("ensure_wallet_backend should succeed offline");

    // A User identity carrying one plaintext (Clear) private key.
    let pv = PlatformVersion::latest();
    let key = IdentityPublicKey::random_key(1, Some(1), pv);
    let key_id = key.id();
    let mut private_keys = KeyStorage::default();
    private_keys.insert_at(
        (PrivateKeyTarget::PrivateKeyOnMainIdentity, key_id),
        (
            QualifiedIdentityPublicKey::from(key),
            PrivateKeyData::Clear(crate::test_support::keys::secret_bytes()),
        ),
    );
    let identity_id = Identifier::from([0x33u8; 32]);
    let identity = Identity::create_basic_identity(identity_id, pv).expect("basic identity");
    let qi = QualifiedIdentity {
        identity,
        associated_voter_identity: None,
        associated_operator_identity: None,
        associated_owner_key_id: None,
        identity_type: IdentityType::User,
        alias: None,
        private_keys,
        dpns_names: vec![],
        associated_wallets: BTreeMap::new(),
        secret_access: None,
        wallet_index: None,
        top_ups: BTreeMap::new(),
        status: IdentityStatus::Active,
        network: Network::Testnet,
    };

    // Vault-first insert: the Clear key moves into the vault and the record
    // carries an InVault placeholder.
    ctx.insert_local_qualified_identity(&qi, &None)
        .expect("persist local identity");

    let store = ctx.secret_store();
    let view = IdentityKeyView::new(&store, identity_id.to_buffer());

    assert_eq!(
        ctx.local_identity_ids().expect("list ids before clear"),
        vec![identity_id],
        "precondition: the identity is stored locally before clear"
    );
    assert!(
        view.get(&PrivateKeyTarget::PrivateKeyOnMainIdentity, key_id)
            .expect("vault read before clear")
            .is_some(),
        "precondition: the identity private key is in the vault before clear"
    );

    ctx.clear_network_database()
        .await
        .expect("clear_network_database should succeed");

    assert!(
        ctx.local_identity_ids()
            .expect("list ids after clear")
            .is_empty(),
        "clear must remove every local identity record"
    );
    assert!(
        view.get(&PrivateKeyTarget::PrivateKeyOnMainIdentity, key_id)
            .expect("vault read after clear")
            .is_none(),
        "clear must wipe the identity private key from the vault"
    );

    ctx.wallet_backend()
        .expect("backend wired")
        .shutdown()
        .await;
}

/// A masternode removal must report an incomplete clear when its voting,
/// owner, or payout key cannot be deleted from the vault.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn clear_network_database_reports_incomplete_when_masternode_key_delete_fails() {
    use crate::model::qualified_identity::encrypted_key_storage::{KeyStorage, PrivateKeyData};
    use crate::model::qualified_identity::qualified_identity_public_key::QualifiedIdentityPublicKey;
    use crate::model::qualified_identity::{
        IdentityStatus, IdentityType, PrivateKeyTarget, QualifiedIdentity,
    };
    use dash_sdk::dpp::identity::Identity;
    use dash_sdk::dpp::identity::Purpose;
    use dash_sdk::dpp::identity::identity_public_key::accessors::v0::{
        IdentityPublicKeyGettersV0, IdentityPublicKeySettersV0,
    };
    use dash_sdk::dpp::version::PlatformVersion;
    use dash_sdk::platform::{Identifier, IdentityPublicKey};
    use std::collections::BTreeMap;
    use std::os::unix::fs::PermissionsExt;

    if !crate::test_support::file_modes_deny_access() {
        eprintln!("skipped: file modes do not deny this process access");
        return;
    }
    let (ctx, sender, tmp) = offline_testnet_context();
    ctx.ensure_wallet_backend(sender)
        .await
        .expect("ensure_wallet_backend should succeed offline");

    let pv = PlatformVersion::latest();
    let identity_id = Identifier::from([0x73u8; 32]);
    let mut private_keys = KeyStorage::default();
    let key_specs = [
        (
            1,
            Purpose::VOTING,
            PrivateKeyTarget::PrivateKeyOnVoterIdentity,
        ),
        (
            2,
            Purpose::OWNER,
            PrivateKeyTarget::PrivateKeyOnMainIdentity,
        ),
        (
            3,
            Purpose::TRANSFER,
            PrivateKeyTarget::PrivateKeyOnMainIdentity,
        ),
    ];
    for (key_id, purpose, target) in key_specs {
        let mut key = IdentityPublicKey::random_key(key_id, Some(1), pv);
        key.set_purpose(purpose);
        private_keys.insert_at(
            (target, key.id()),
            (
                QualifiedIdentityPublicKey::from(key),
                PrivateKeyData::Clear(crate::test_support::keys::secret_bytes()),
            ),
        );
    }
    let identity = Identity::create_basic_identity(identity_id, pv).expect("basic identity");
    let qi = QualifiedIdentity {
        identity,
        associated_voter_identity: None,
        associated_operator_identity: None,
        associated_owner_key_id: Some(2),
        identity_type: IdentityType::Masternode,
        alias: Some("Removal failure masternode".to_string()),
        private_keys,
        dpns_names: vec![],
        associated_wallets: BTreeMap::new(),
        secret_access: None,
        wallet_index: None,
        top_ups: BTreeMap::new(),
        status: IdentityStatus::Active,
        network: Network::Testnet,
    };
    ctx.insert_local_qualified_identity(&qi, &None)
        .expect("persist masternode identity");

    let secrets_dir = tmp.path().join("secrets");
    std::fs::set_permissions(&secrets_dir, std::fs::Permissions::from_mode(0o500))
        .expect("make vault directory read-only");
    let result = ctx.clear_network_database().await;
    std::fs::set_permissions(&secrets_dir, std::fs::Permissions::from_mode(0o700))
        .expect("restore vault directory permissions");

    ctx.wallet_backend()
        .expect("backend wired")
        .shutdown()
        .await;

    match result {
        Err(TaskError::WalletDataClearIncomplete {
            failed,
            first_error,
        }) => {
            assert!(failed >= 1, "at least one vault-key delete must fail");
            assert!(
                matches!(first_error.as_ref(), TaskError::SecretStoreAccessDenied { source }
                    if matches!(source.as_ref(), platform_wallet_storage::secrets::SecretStoreError::Io(io)
                        if io.source.kind() == std::io::ErrorKind::PermissionDenied)),
                "the first failure must preserve the denied vault's I/O cause: {first_error:?}"
            );
        }
        other => panic!("masternode key deletion failure must make clear incomplete: {other:?}"),
    }
}

/// When upstream refuses the shielded reset because one of its own shielded
/// operations runs, Clear Database must delete nothing — no seed, no wallet
/// record — and say to clear again once the operation has finished, instead
/// of deleting the keys and leaving the shielded data behind.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn clear_network_database_deletes_nothing_when_upstream_refuses_the_shielded_reset() {
    let (ctx, sender, _tmp) = offline_testnet_context();
    ctx.ensure_wallet_backend(sender)
        .await
        .expect("ensure_wallet_backend should succeed offline");
    let seed = crate::test_support::keys::seed();
    let wallet = crate::model::wallet::Wallet::new_from_seed(seed, Network::Testnet, None, None)
        .expect("build wallet");
    let seed_hash = wallet.seed_hash();
    ctx.register_wallet(wallet, &seed, WalletOrigin::Fresh)
        .expect("register wallet");
    // Wait for the background upstream-registration subtask to release its
    // Clear Database admission so Clear reaches upstream's shielded refusal.
    let _ = ctx.subtasks.shutdown_async().await;
    let backend = ctx.wallet_backend().expect("backend wired");
    backend.set_clear_shielded_test_refusal(true);

    let result = ctx.clear_network_database().await;

    let seed_kept = WalletSeedView::new(&ctx.secret_store())
        .get_raw(&seed_hash)
        .expect("vault read")
        .is_some();
    let meta_kept = WalletMetaView::new(&ctx.app_kv())
        .get(Network::Testnet, &seed_hash)
        .is_some();
    let wallet_loaded = ctx.wallet_context().has_hd_wallets();
    backend.shutdown().await;

    assert!(
        matches!(result, Err(TaskError::WalletDataClearShieldedBusy { .. })),
        "a refused shielded reset must stop the clear: {result:?}"
    );
    assert!(
        seed_kept,
        "the seed must not be deleted when nothing can be cleared"
    );
    assert!(
        meta_kept,
        "the wallet record must not be deleted when nothing can be cleared"
    );
    assert!(
        wallet_loaded,
        "the wallet must stay loaded when nothing was cleared"
    );
}

/// Register a password-protected wallet whose vault holds only the legacy
/// AES-GCM seed envelope, the format a lazy re-wrap upgrades. Returns the seed
/// hash, the seed and the closed wallet.
fn register_legacy_protected_wallet(
    ctx: &Arc<AppContext>,
    password: &str,
) -> (WalletSeedHash, [u8; 64], Arc<RwLock<Wallet>>) {
    use crate::model::wallet::encryption::{EncryptedEnvelope, encrypt_message};

    let seed = crate::test_support::keys::seed();
    let wallet = Wallet::new_from_seed(
        seed,
        Network::Testnet,
        None,
        Some(&Secret::new(password.to_string())),
    )
    .expect("build protected wallet");
    let (seed_hash, wallet) = ctx
        .register_wallet(wallet, &seed, WalletOrigin::Imported)
        .expect("register protected wallet");
    wallet.write_recover().wallet_seed.close();

    let EncryptedEnvelope {
        ciphertext,
        salt,
        nonce,
    } = encrypt_message(&seed, password).expect("encrypt legacy envelope");
    let store = ctx.secret_store();
    let view = WalletSeedView::new(&store);
    view.set(
        &seed_hash,
        &StoredSeedEnvelope {
            encrypted_seed: zeroize::Zeroizing::new(ciphertext),
            salt,
            nonce,
            password_hint: None,
            uses_password: true,
            xpub_encoded: Vec::new(),
        },
    )
    .expect("write legacy envelope");
    view.delete_raw(&seed_hash).expect("drop current seed copy");
    assert_eq!(
        view.scheme(&seed_hash).expect("vault scheme"),
        crate::wallet_backend::secret_seam::SecretScheme::Absent,
        "precondition: only the legacy envelope holds the seed"
    );
    (seed_hash, seed, wallet)
}

/// Pass one wait of a test pause from the test body without blocking the
/// runtime, failing if the paused party never arrives.
async fn pass_test_pause(pause: &Arc<std::sync::Barrier>) {
    let pause = Arc::clone(pause);
    let (arrived, wait) = tokio::sync::oneshot::channel();
    std::thread::spawn(move || {
        pause.wait();
        let _ = arrived.send(());
    });
    tokio::time::timeout(std::time::Duration::from_secs(30), wait)
        .await
        .expect("the paused party arrived")
        .expect("pause thread");
}

/// Run Clear Database at both legacy re-wrap pause points of `SecretAccess`:
/// after the legacy read and after the re-wrap.
async fn clear_at_rewrite_pauses(
    ctx: &Arc<AppContext>,
    pause: &Arc<std::sync::Barrier>,
) -> Vec<Result<(), TaskError>> {
    let mut clears = Vec::with_capacity(2);
    for _ in 0..2 {
        pass_test_pause(pause).await;
        clears.push(ctx.clear_network_database().await);
        pass_test_pause(pause).await;
    }
    clears
}

fn assert_clears_refused(clears: &[Result<(), TaskError>]) {
    for (point, cleared) in ["after the legacy read", "after the re-wrap"]
        .iter()
        .zip(clears)
    {
        assert!(
            matches!(cleared, Err(TaskError::WalletDataClearShieldedBusy { .. })),
            "Clear must be refused {point}: {cleared:?}"
        );
    }
}

/// Import a password-protected key whose vault entry is in the legacy
/// AES-GCM `SingleKeyEntry` format, the format a lazy re-wrap upgrades.
/// Returns its address.
fn import_legacy_protected_key(ctx: &Arc<AppContext>, passphrase: &str) -> String {
    use crate::model::wallet::alias::AliasSource;
    use crate::wallet_backend::secret_seam::{SecretScheme, SecretSeam};
    use crate::wallet_backend::single_key::{
        ImportPassphrase, label_for_address, single_key_namespace_id,
    };
    use crate::wallet_backend::single_key_entry::SingleKeyEntry;
    use dash_sdk::dpp::dashcore::PrivateKey;

    let backend = ctx.wallet_backend().expect("backend wired");
    let wif = crate::test_support::keys::wif(Network::Testnet);
    let key = backend
        .single_key()
        .import_wif_with_passphrase(
            &wif,
            AliasSource::UserEntered("Legacy key".into()),
            ImportPassphrase {
                passphrase: Some(zeroize::Zeroizing::new(passphrase.to_string())),
                hint: None,
            },
        )
        .expect("protected import");
    let private_key = PrivateKey::from_wif(&wif).expect("wif");
    let raw: zeroize::Zeroizing<[u8; 32]> = private_key.inner.to_bytes();
    let public_key = private_key.public_key().inner.to_compressed().to_vec();
    let payload = SingleKeyEntry::protected(&raw, passphrase, None, public_key)
        .expect("build legacy entry")
        .encode()
        .expect("encode legacy entry");
    let label = label_for_address(&key.address);
    ctx.secret_store()
        .set(
            &single_key_namespace_id(),
            &label,
            &platform_wallet_storage::secrets::SecretBytes::from_slice(&payload),
        )
        .expect("write legacy entry");
    assert_eq!(
        SecretSeam::new(&ctx.secret_store())
            .scheme(&single_key_namespace_id(), &label)
            .expect("vault scheme"),
        SecretScheme::Unprotected,
        "precondition: the key is stored in the legacy format"
    );
    key.address
}

fn single_key_scheme(
    ctx: &Arc<AppContext>,
    address: &str,
) -> crate::wallet_backend::secret_seam::SecretScheme {
    use crate::wallet_backend::single_key::{label_for_address, single_key_namespace_id};

    crate::wallet_backend::secret_seam::SecretSeam::new(&ctx.secret_store())
        .scheme(&single_key_namespace_id(), &label_for_address(address))
        .expect("vault scheme")
}

/// A signing prompt that resolves a legacy protected imported key re-wraps it
/// to Tier-2. Clear Database must be refused from the legacy read until the
/// re-wrap is written, and leave no copy of the key afterwards.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn clear_database_never_completes_under_a_legacy_single_key_rewrite() {
    use crate::wallet_backend::SecretScope;
    use crate::wallet_backend::secret_prompt::test_support::{ScriptedAnswer, TestPrompt};
    use crate::wallet_backend::secret_seam::SecretScheme;

    let (ctx, sender, _tmp) = offline_testnet_context();
    let passphrase = hex::encode(crate::test_support::keys::secret_bytes());
    ctx.install_secret_prompt(Arc::new(TestPrompt::new([ScriptedAnswer::once(
        &passphrase,
    )])));
    ctx.ensure_wallet_backend(sender)
        .await
        .expect("wire backend");
    let backend = ctx.wallet_backend().expect("backend wired");
    let address = import_legacy_protected_key(&ctx, &passphrase);

    let pause = backend.secret_access().set_legacy_rewrite_test_pause();
    let signing = {
        let access = backend.secret_access();
        let runtime = tokio::runtime::Handle::current();
        let address = address.clone();
        tokio::task::spawn_blocking(move || {
            runtime.block_on(
                access.with_secret(&SecretScope::SingleKey { address }, |pt| {
                    Ok(pt.expose_single_key().is_some())
                }),
            )
        })
    };
    let clears = clear_at_rewrite_pauses(&ctx, &pause).await;
    let resolved = signing
        .await
        .expect("signing task")
        .expect("the legacy key resolves");

    assert!(resolved);
    assert_clears_refused(&clears);
    assert_eq!(
        single_key_scheme(&ctx, &address),
        SecretScheme::Protected,
        "the re-wrap keeps the key protected"
    );
    ctx.clear_network_database()
        .await
        .expect("clear after the re-wrap");
    assert_eq!(
        single_key_scheme(&ctx, &address),
        SecretScheme::Absent,
        "Clear leaves no copy of the key"
    );
    backend.shutdown().await;
}

/// The imported-key Unlock re-wraps a legacy protected key to Tier-2 while it
/// checks the password. Clear Database must be refused meanwhile: a re-wrap
/// landing after Clear would leave a copy no later Clear can find.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn clear_database_is_refused_while_imported_key_unlock_rewraps() {
    use crate::wallet_backend::secret_seam::SecretScheme;

    let (ctx, sender, _tmp) = offline_testnet_context();
    ctx.ensure_wallet_backend(sender)
        .await
        .expect("wire backend");
    let backend = ctx.wallet_backend().expect("backend wired");
    let passphrase = hex::encode(crate::test_support::keys::secret_bytes());
    let address = import_legacy_protected_key(&ctx, &passphrase);

    let pause = ctx.wallet_context().set_single_key_verify_test_pause();
    let unlock = {
        let ctx = Arc::clone(&ctx);
        let address = address.clone();
        let passphrase = passphrase.clone();
        tokio::task::spawn_blocking(move || ctx.verify_single_key_passphrase(&address, &passphrase))
    };
    // The legacy entry is decrypted; its re-wrap has not been written yet.
    pass_test_pause(&pause).await;
    let cleared = ctx.clear_network_database().await;
    pass_test_pause(&pause).await;
    let unlocked = unlock.await.expect("unlock task");
    let key_left = single_key_scheme(&ctx, &address) != SecretScheme::Absent;

    assert!(
        !(cleared.is_ok() && key_left),
        "a Clear reported complete must leave no copy of the key"
    );
    assert!(
        matches!(cleared, Err(TaskError::WalletDataClearShieldedBusy { .. })),
        "Clear must be refused while the unlock re-wraps the key: {cleared:?}"
    );
    unlocked.expect("the unlock completes after the refused Clear");
    assert_eq!(
        single_key_scheme(&ctx, &address),
        SecretScheme::Protected,
        "the unlock re-wrapped the key to Tier-2"
    );
    ctx.clear_network_database()
        .await
        .expect("clear after the unlock");
    assert_eq!(
        single_key_scheme(&ctx, &address),
        SecretScheme::Absent,
        "Clear leaves no copy of the key"
    );
    backend.shutdown().await;
}

/// A signing prompt that resolves a legacy protected seed re-wraps it to the
/// current format. Clear Database must never report success while that
/// re-wrap can still land: the copy would outlive the Clear.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn clear_database_never_completes_under_a_legacy_seed_rewrite() {
    use crate::wallet_backend::SecretScope;
    use crate::wallet_backend::secret_prompt::test_support::{ScriptedAnswer, TestPrompt};
    use crate::wallet_backend::secret_seam::SecretScheme;

    let (ctx, sender, _tmp) = offline_testnet_context();
    let password = hex::encode(crate::test_support::keys::secret_bytes());
    let (seed_hash, seed, _wallet) = register_legacy_protected_wallet(&ctx, &password);
    ctx.install_secret_prompt(Arc::new(TestPrompt::new([ScriptedAnswer::once(&password)])));
    ctx.ensure_wallet_backend(sender)
        .await
        .expect("wire backend");
    let backend = ctx.wallet_backend().expect("backend wired");
    drop(
        backend
            .try_exclude_shielded_operations()
            .expect("precondition: no wallet operation holds admission"),
    );
    let store = ctx.secret_store();
    let view = WalletSeedView::new(&store);

    let pause = backend.secret_access().set_legacy_rewrite_test_pause();
    let signing = {
        let access = backend.secret_access();
        let runtime = tokio::runtime::Handle::current();
        tokio::task::spawn_blocking(move || {
            runtime.block_on(
                access.with_secret(&SecretScope::HdSeed { seed_hash }, |pt| {
                    Ok(pt.expose_hd_seed().copied())
                }),
            )
        })
    };
    let clears = clear_at_rewrite_pauses(&ctx, &pause).await;
    let resolved = signing
        .await
        .expect("signing task")
        .expect("the legacy seed resolves");
    let seed_left = view.contains(&seed_hash).expect("vault read");

    assert_eq!(resolved, Some(seed));
    assert!(
        !(clears.iter().any(Result::is_ok) && seed_left),
        "a Clear reported complete must leave no copy of the seed"
    );
    assert_clears_refused(&clears);
    assert_eq!(
        view.scheme(&seed_hash).expect("vault scheme"),
        SecretScheme::Protected,
        "the re-wrap keeps the seed protected"
    );

    ctx.clear_network_database()
        .await
        .expect("clear after the re-wrap");
    assert!(
        !view.contains(&seed_hash).expect("vault read"),
        "Clear leaves no copy of the seed"
    );
    backend.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn wallet_unlock_is_refused_while_clear_database_has_admission() {
    use crate::wallet_backend::secret_seam::SecretScheme;

    let (ctx, sender, _tmp) = offline_testnet_context();
    let password = hex::encode(crate::test_support::keys::secret_bytes());
    let (seed_hash, _seed, wallet) = register_legacy_protected_wallet(&ctx, &password);
    ctx.ensure_wallet_backend(sender)
        .await
        .expect("wire backend");
    let backend = ctx.wallet_backend().expect("backend wired");
    let store = ctx.secret_store();
    let view = WalletSeedView::new(&store);
    let pause = backend.set_clear_test_pause();
    let clear = {
        let ctx = Arc::clone(&ctx);
        tokio::spawn(async move { ctx.clear_network_database().await })
    };
    tokio::time::timeout(std::time::Duration::from_secs(30), pause.wait())
        .await
        .expect("clear acquired admission");

    let unlock =
        ctx.handle_wallet_unlocked(&wallet, &password, WalletUnlockRetention::OperationOnly);
    let scheme_during_clear = view.scheme(&seed_hash).expect("vault scheme");
    let legacy_during_clear = view.get(&seed_hash).expect("vault read").is_some();
    pause.wait().await;
    clear.await.expect("clear task").expect("clear wallet data");

    assert!(matches!(unlock, Err(TaskError::WalletUnlockDuringClear)));
    assert_eq!(
        scheme_during_clear,
        SecretScheme::Absent,
        "a refused unlock writes no current copy of the seed"
    );
    assert!(
        legacy_during_clear,
        "the legacy envelope is still there for Clear to delete"
    );
    assert!(!wallet.read_recover().is_open());
    assert!(
        !view.contains(&seed_hash).expect("vault read"),
        "Clear leaves no copy of the seed"
    );
    backend.shutdown().await;
}

/// Clear Database must be refused for as long as a password unlock holds its
/// admission, up to the moment the unlock has saved the seed in the current
/// format.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn clear_database_is_refused_while_wallet_unlock_saves_the_seed() {
    use crate::wallet_backend::secret_seam::SecretScheme;

    let (ctx, sender, _tmp) = offline_testnet_context();
    let password = hex::encode(crate::test_support::keys::secret_bytes());
    let (seed_hash, _seed, wallet) = register_legacy_protected_wallet(&ctx, &password);
    ctx.ensure_wallet_backend(sender)
        .await
        .expect("wire backend");
    let backend = ctx.wallet_backend().expect("backend wired");
    let store = ctx.secret_store();
    let view = WalletSeedView::new(&store);

    let pause = backend.set_unlock_test_pause();
    let unlock = {
        let ctx = Arc::clone(&ctx);
        let wallet = Arc::clone(&wallet);
        let password = password.clone();
        tokio::task::spawn_blocking(move || {
            ctx.handle_wallet_unlocked(&wallet, &password, WalletUnlockRetention::UntilAppClose)
        })
    };
    // The unlock holds its admission; it has not saved the seed yet.
    pass_test_pause(&pause).await;
    let refused = ctx.clear_network_database().await;
    let legacy_kept = view.get(&seed_hash).expect("vault read").is_some();
    pass_test_pause(&pause).await;
    let unlocked = unlock.await.expect("unlock task");

    assert!(
        matches!(refused, Err(TaskError::WalletDataClearShieldedBusy { .. })),
        "Clear must be refused while the unlock holds its admission: {refused:?}"
    );
    assert!(legacy_kept, "a refused Clear deletes nothing");
    unlocked.expect("the unlock completes after the refused Clear");
    assert!(wallet.read_recover().is_open());
    assert_eq!(
        view.scheme(&seed_hash).expect("vault scheme"),
        SecretScheme::Protected,
        "the unlock saved the seed in the current format"
    );

    // The unlock's registration subtask holds admission while it runs.
    let _ = ctx.subtasks.shutdown_async().await;
    ctx.clear_network_database()
        .await
        .expect("clear after the unlock");
    assert!(
        !view.contains(&seed_hash).expect("vault read"),
        "Clear leaves no copy of the seed"
    );
    backend.shutdown().await;
}

/// Seed a no-password wallet on disk using only the legacy `envelope.v1` and
/// `WalletMeta` (no `seed.raw.v1`), so hydration will attempt eager re-store.
fn seed_legacy_no_password_wallet_on_disk(ctx: &Arc<AppContext>) -> (WalletSeedHash, [u8; 64]) {
    let seed = crate::test_support::keys::seed();
    let wallet = Wallet::new_from_seed(seed, Network::Testnet, None, None)
        .expect("build no-password wallet");
    let seed_hash = wallet.seed_hash();
    let xpub_encoded = wallet
        .master_bip44_ecdsa_extended_public_key
        .encode()
        .to_vec();
    let store = ctx.secret_store();
    let view = WalletSeedView::new(&store);
    view.set(
        &seed_hash,
        &StoredSeedEnvelope {
            encrypted_seed: zeroize::Zeroizing::new(seed.to_vec()),
            salt: Vec::new(),
            nonce: Vec::new(),
            password_hint: None,
            uses_password: false,
            xpub_encoded: xpub_encoded.clone(),
        },
    )
    .expect("write legacy no-password envelope");
    WalletMetaView::new(&ctx.app_kv())
        .set(
            Network::Testnet,
            &seed_hash,
            &WalletMeta {
                alias: "Legacy hydration wallet".to_string(),
                is_main: false,
                core_wallet_name: None,
                xpub_encoded,
                uses_password: false,
                password_hint: None,
            },
        )
        .expect("write wallet meta");
    assert_eq!(
        view.scheme(&seed_hash).expect("vault scheme"),
        crate::wallet_backend::secret_seam::SecretScheme::Absent,
        "precondition: only the legacy envelope holds the seed"
    );
    (seed_hash, seed)
}

/// Run Clear Database while a writer is paused at `pause` (which may hold
/// `wallet_context.writer`), then release `pause`. When Clear is refused
/// immediately it returns before `pause` is released; if Clear instead runs
/// into `wallet_context().clear()` and blocks on the paused writer, the
/// timeout releases `pause` so the test fails cleanly rather than hanging.
async fn clear_while_paused_and_release(
    ctx: &Arc<AppContext>,
    pause: &Arc<std::sync::Barrier>,
) -> Result<(), TaskError> {
    let mut clear = {
        let ctx = Arc::clone(ctx);
        tokio::spawn(async move { ctx.clear_network_database().await })
    };
    match tokio::time::timeout(std::time::Duration::from_secs(3), &mut clear).await {
        Ok(result) => {
            pass_test_pause(pause).await;
            result.expect("clear task")
        }
        Err(_) => {
            pass_test_pause(pause).await;
            tokio::time::timeout(std::time::Duration::from_secs(30), clear)
                .await
                .expect("clear finishes after pause release")
                .expect("clear task")
        }
    }
}

/// Hydration eagerly re-stores a legacy no-password seed envelope as
/// `seed.raw.v1`. Clear Database must be refused while that re-store is in
/// flight so it cannot delete the metadata and leave an orphaned raw seed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn clear_database_is_refused_while_hydration_rewrites_no_password_seed() {
    use crate::wallet_backend::secret_seam::SecretScheme;

    let (ctx, sender, _tmp) = offline_testnet_context();
    ctx.ensure_wallet_backend(sender)
        .await
        .expect("wire backend");
    let backend = ctx.wallet_backend().expect("backend wired");
    let (seed_hash, _seed) = seed_legacy_no_password_wallet_on_disk(&ctx);
    let store = ctx.secret_store();
    let view = WalletSeedView::new(&store);

    let pause = backend.set_hydration_eager_rewrite_test_pause();
    let hydration = {
        let backend = Arc::clone(&backend);
        let ctx = Arc::clone(&ctx);
        tokio::task::spawn_blocking(move || backend.hydrate_context_wallets(&ctx))
    };
    // Hydration has read the legacy envelope and has not written `seed.raw.v1` yet.
    pass_test_pause(&pause).await;
    let refused = clear_while_paused_and_release(&ctx, &pause).await;
    let hydrated = hydration.await.expect("hydration task");
    let seed_left = view.contains(&seed_hash).expect("vault read");

    assert!(
        !(refused.is_ok() && seed_left),
        "a Clear reported complete must leave no orphaned seed"
    );
    assert!(
        matches!(refused, Err(TaskError::WalletDataClearShieldedBusy { .. })),
        "Clear must be refused while hydration rewrites a legacy seed: {refused:?}"
    );
    hydrated.expect("hydration completes after the refused Clear");
    assert_eq!(
        view.scheme(&seed_hash).expect("vault scheme"),
        SecretScheme::Unprotected,
        "hydration eagerly re-stored the no-password seed"
    );

    ctx.clear_network_database()
        .await
        .expect("clear after hydration");
    assert!(
        !view.contains(&seed_hash).expect("vault read"),
        "second Clear leaves no copy of the seed"
    );
    backend.shutdown().await;
}

/// While Clear Database holds exclusive access, hydration must skip its eager
/// `seed.raw.v1` re-store so no raw seed is written during the wipe.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hydration_skips_eager_seed_restore_while_clear_runs() {
    use crate::wallet_backend::secret_seam::SecretScheme;

    let (ctx, sender, _tmp) = offline_testnet_context();
    ctx.ensure_wallet_backend(sender)
        .await
        .expect("wire backend");
    let backend = ctx.wallet_backend().expect("backend wired");
    let (seed_hash, _seed) = seed_legacy_no_password_wallet_on_disk(&ctx);
    let store = ctx.secret_store();
    let view = WalletSeedView::new(&store);

    let pause = backend.set_clear_test_pause();
    let clear = {
        let ctx = Arc::clone(&ctx);
        tokio::spawn(async move { ctx.clear_network_database().await })
    };
    tokio::time::timeout(std::time::Duration::from_secs(30), pause.wait())
        .await
        .expect("clear acquired admission");

    backend
        .hydrate_context_wallets(&ctx)
        .expect("hydration still reconstructs while Clear holds admission");
    let scheme_during_clear = view.scheme(&seed_hash).expect("vault scheme");
    tokio::time::timeout(std::time::Duration::from_secs(30), pause.wait())
        .await
        .expect("release clear");
    clear.await.expect("clear task").expect("clear wallet data");

    assert_eq!(
        scheme_during_clear,
        SecretScheme::Absent,
        "hydration must skip eager seed re-store while Clear runs"
    );
    assert!(
        !view.contains(&seed_hash).expect("vault read"),
        "Clear leaves no copy of the seed"
    );
    backend.shutdown().await;
}

/// Wallet registration writes the seed to the vault before writing `WalletMeta`.
/// Clear Database must be refused while registration is in flight so it cannot
/// miss the new seed and report a clean wipe while registration finishes.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn clear_database_is_refused_while_wallet_registration_writes_seed() {
    let (ctx, sender, _tmp) = offline_testnet_context();
    ctx.ensure_wallet_backend(sender)
        .await
        .expect("wire backend");
    let backend = ctx.wallet_backend().expect("backend wired");
    let seed = crate::test_support::keys::seed();
    let wallet = Wallet::new_from_seed(seed, Network::Testnet, None, None).expect("build wallet");
    let seed_hash = wallet.seed_hash();
    let store = ctx.secret_store();
    let view = WalletSeedView::new(&store);

    let pause = backend.set_wallet_register_test_pause();
    let registration = {
        let ctx = Arc::clone(&ctx);
        tokio::task::spawn_blocking(move || ctx.register_wallet(wallet, &seed, WalletOrigin::Fresh))
    };
    // Registration has written the seed to the vault and has not written WalletMeta yet.
    pass_test_pause(&pause).await;
    let refused = clear_while_paused_and_release(&ctx, &pause).await;
    let registered = registration.await.expect("registration task");
    let seed_left = view.contains(&seed_hash).expect("vault read");

    assert!(
        !(refused.is_ok() && seed_left),
        "a Clear reported complete must leave no surviving or orphaned seed"
    );
    assert!(
        matches!(refused, Err(TaskError::WalletDataClearShieldedBusy { .. })),
        "Clear must be refused while wallet registration writes a seed: {refused:?}"
    );
    registered.expect("wallet registration completes after the refused Clear");
    assert!(
        WalletMetaView::new(&ctx.app_kv())
            .get(Network::Testnet, &seed_hash)
            .is_some(),
        "registered wallet metadata is present"
    );

    let _ = ctx.subtasks.shutdown_async().await;
    ctx.clear_network_database()
        .await
        .expect("clear after wallet registration");
    assert!(
        !view.contains(&seed_hash).expect("vault read"),
        "second Clear leaves no copy of the seed"
    );
    assert!(
        WalletMetaView::new(&ctx.app_kv())
            .get(Network::Testnet, &seed_hash)
            .is_none(),
        "second Clear removes wallet metadata"
    );
    backend.shutdown().await;
}

/// While Clear Database holds exclusive access, registering a new wallet must
/// be refused immediately without writing any seed or metadata.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn wallet_registration_is_refused_while_clear_database_runs() {
    let (ctx, sender, _tmp) = offline_testnet_context();
    ctx.ensure_wallet_backend(sender)
        .await
        .expect("wire backend");
    let backend = ctx.wallet_backend().expect("backend wired");
    let seed = crate::test_support::keys::seed();
    let wallet = Wallet::new_from_seed(seed, Network::Testnet, None, None).expect("build wallet");
    let seed_hash = wallet.seed_hash();
    let store = ctx.secret_store();
    let view = WalletSeedView::new(&store);

    let pause = backend.set_clear_test_pause();
    let clear = {
        let ctx = Arc::clone(&ctx);
        tokio::spawn(async move { ctx.clear_network_database().await })
    };
    tokio::time::timeout(std::time::Duration::from_secs(30), pause.wait())
        .await
        .expect("clear acquired admission");

    let registered = ctx.register_wallet(wallet, &seed, WalletOrigin::Fresh);
    let seed_during_clear = view.contains(&seed_hash).expect("vault read");
    let meta_during_clear = WalletMetaView::new(&ctx.app_kv())
        .get(Network::Testnet, &seed_hash)
        .is_some();

    tokio::time::timeout(std::time::Duration::from_secs(30), pause.wait())
        .await
        .expect("release clear");
    clear.await.expect("clear task").expect("clear wallet data");

    assert!(
        matches!(registered, Err(TaskError::WalletSaveDuringClear)),
        "wallet registration must be refused while Clear runs: {registered:?}"
    );
    assert!(
        !seed_during_clear,
        "a refused wallet registration must write no seed"
    );
    assert!(
        !meta_during_clear,
        "a refused wallet registration must write no metadata"
    );
    assert!(
        !view.contains(&seed_hash).expect("vault read"),
        "Clear leaves no copy of the seed"
    );
    backend.shutdown().await;
}

/// If Clear Database completes after `register_wallet` returns and before the
/// `wallet_upstream_registration` subtask acquires admission, the subtask's
/// `contains_hd` re-check must skip `register_wallet_from_seed` so no cleared
/// wallet is re-registered upstream.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn upstream_registration_subtask_skips_wallet_cleared_before_admission() {
    let (ctx, sender, _tmp) = offline_testnet_context();
    ctx.ensure_wallet_backend(sender)
        .await
        .expect("wire backend");
    let backend = ctx.wallet_backend().expect("backend wired");
    let seed = crate::test_support::keys::seed();
    let wallet = Wallet::new_from_seed(seed, Network::Testnet, None, None).expect("build wallet");

    let pause = backend.set_upstream_register_subtask_test_pause();
    ctx.register_wallet(wallet, &seed, WalletOrigin::Fresh)
        .expect("register wallet");
    // Wait until the subtask is spawned and paused before taking admission.
    tokio::time::timeout(std::time::Duration::from_secs(30), pause.wait())
        .await
        .expect("upstream registration subtask reached pre-admission pause");

    let clear_result = ctx.clear_network_database().await;

    // Release the subtask before any assertion so a failure cannot hang CI.
    tokio::time::timeout(std::time::Duration::from_secs(30), pause.wait())
        .await
        .expect("release upstream registration subtask");
    let _ = ctx.subtasks.shutdown_async().await;

    let upstream = backend.upstream_wallet_ids().await;
    backend.shutdown().await;

    clear_result.expect("clear succeeds while subtask has not acquired admission");
    assert!(
        upstream.is_empty(),
        "subtask must not re-register a cleared wallet upstream: {upstream:?}"
    );
}

/// While the spawned `wallet_upstream_registration` subtask holds shared
/// admission across `register_wallet_from_seed`, Clear Database must be
/// refused with `WalletDataClearShieldedBusy`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn clear_database_is_refused_while_upstream_registration_subtask_registers() {
    let (ctx, sender, _tmp) = offline_testnet_context();
    ctx.ensure_wallet_backend(sender)
        .await
        .expect("wire backend");
    let backend = ctx.wallet_backend().expect("backend wired");
    let seed = crate::test_support::keys::seed();
    let wallet = Wallet::new_from_seed(seed, Network::Testnet, None, None).expect("build wallet");

    let pause = backend.set_upstream_register_subtask_admitted_test_pause();
    ctx.register_wallet(wallet, &seed, WalletOrigin::Fresh)
        .expect("register wallet");
    // Wait until the subtask holds admission and is paused before register_wallet_from_seed.
    tokio::time::timeout(std::time::Duration::from_secs(30), pause.wait())
        .await
        .expect("upstream registration subtask paused after acquiring admission");

    let refused = ctx.clear_network_database().await;

    // Release the subtask before any assertion so a failure cannot hang CI.
    tokio::time::timeout(std::time::Duration::from_secs(30), pause.wait())
        .await
        .expect("release upstream registration subtask");
    let _ = ctx.subtasks.shutdown_async().await;

    assert!(
        matches!(refused, Err(TaskError::WalletDataClearShieldedBusy { .. })),
        "Clear must be refused while wallet_upstream_registration runs: {refused:?}"
    );

    ctx.clear_network_database()
        .await
        .expect("second Clear succeeds once upstream registration finishes");
    let remaining = backend.upstream_wallet_ids().await;
    backend.shutdown().await;
    assert!(
        remaining.is_empty(),
        "second Clear removes the upstream wallet: {remaining:?}"
    );
}

/// Imported-key registration persists metadata before writing the private key
/// to the vault. Clear Database must be refused while the import is in flight
/// so it cannot delete the metadata and leave an orphaned private key behind.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn clear_database_is_refused_while_single_key_import_writes_secret() {
    use crate::model::wallet::alias::AliasSource;
    use crate::wallet_backend::secret_seam::SecretScheme;
    use crate::wallet_backend::single_key::ImportPassphrase;

    let (ctx, sender, _tmp) = offline_testnet_context();
    ctx.ensure_wallet_backend(sender)
        .await
        .expect("wire backend");
    let backend = ctx.wallet_backend().expect("backend wired");
    let raw = crate::test_support::keys::secret_bytes();
    let wif = testnet_wif_from_raw(&raw);
    let priv_key = dash_sdk::dpp::dashcore::PrivateKey::from_wif(&wif).expect("parse test wif");
    let address = dash_sdk::dpp::dashcore::Address::p2pkh(&priv_key.public_key(), Network::Testnet)
        .to_string();

    let pause = ctx.wallet_context().set_single_key_import_test_pause();
    let import = {
        let ctx = Arc::clone(&ctx);
        let wif = wif.clone();
        tokio::task::spawn_blocking(move || {
            ctx.import_single_key_wif(
                &wif,
                AliasSource::UserEntered("Race key".to_string()),
                ImportPassphrase::default(),
            )
        })
    };
    // Import has persisted metadata and has not written the vault secret yet.
    pass_test_pause(&pause).await;
    let refused = clear_while_paused_and_release(&ctx, &pause).await;
    let imported = import.await.expect("import task");
    let key_left = single_key_scheme(&ctx, &address) != SecretScheme::Absent;

    assert!(
        !(refused.is_ok() && key_left),
        "a Clear reported complete must leave no orphaned imported key"
    );
    assert!(
        matches!(refused, Err(TaskError::WalletDataClearShieldedBusy { .. })),
        "Clear must be refused while single-key import writes a secret: {refused:?}"
    );
    imported.expect("single-key import completes after the refused Clear");
    assert_eq!(
        single_key_scheme(&ctx, &address),
        SecretScheme::Unprotected,
        "imported key was saved to the vault"
    );

    ctx.clear_network_database()
        .await
        .expect("clear after single-key import");
    assert_eq!(
        single_key_scheme(&ctx, &address),
        SecretScheme::Absent,
        "second Clear leaves no copy of the imported key"
    );
    backend.shutdown().await;
}

/// While Clear Database holds exclusive access, importing a private key must
/// be refused immediately without writing any secret or metadata.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn single_key_import_is_refused_while_clear_database_runs() {
    use crate::model::wallet::alias::AliasSource;
    use crate::wallet_backend::secret_seam::SecretScheme;
    use crate::wallet_backend::single_key::ImportPassphrase;

    let (ctx, sender, _tmp) = offline_testnet_context();
    ctx.ensure_wallet_backend(sender)
        .await
        .expect("wire backend");
    let backend = ctx.wallet_backend().expect("backend wired");
    let raw = crate::test_support::keys::secret_bytes();
    let wif = testnet_wif_from_raw(&raw);
    let priv_key = dash_sdk::dpp::dashcore::PrivateKey::from_wif(&wif).expect("parse test wif");
    let address = dash_sdk::dpp::dashcore::Address::p2pkh(&priv_key.public_key(), Network::Testnet)
        .to_string();

    let pause = backend.set_clear_test_pause();
    let clear = {
        let ctx = Arc::clone(&ctx);
        tokio::spawn(async move { ctx.clear_network_database().await })
    };
    tokio::time::timeout(std::time::Duration::from_secs(30), pause.wait())
        .await
        .expect("clear acquired admission");

    let imported = ctx.import_single_key_wif(
        &wif,
        AliasSource::UserEntered("Blocked key".to_string()),
        ImportPassphrase::default(),
    );
    let scheme_during_clear = single_key_scheme(&ctx, &address);
    let persisted_during_clear = backend.single_key().list_persisted();

    tokio::time::timeout(std::time::Duration::from_secs(30), pause.wait())
        .await
        .expect("release clear");
    clear.await.expect("clear task").expect("clear wallet data");

    assert!(
        matches!(imported, Err(TaskError::WalletSaveDuringClear)),
        "single-key import must be refused while Clear runs: {imported:?}"
    );
    assert_eq!(
        scheme_during_clear,
        SecretScheme::Absent,
        "a refused single-key import must write no secret"
    );
    assert!(
        persisted_during_clear.is_empty(),
        "a refused single-key import must write no metadata"
    );
    assert_eq!(
        single_key_scheme(&ctx, &address),
        SecretScheme::Absent,
        "Clear leaves no copy of the imported key"
    );
    backend.shutdown().await;
}

/// `FinishUnwire` copies legacy HD wallet seeds into the vault before copying
/// `WalletMeta`. Clear Database must be refused while `FinishUnwire` is in
/// flight so it cannot miss the migrated seed and report a clean wipe while
/// migration restores the wallet right afterward.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn clear_database_is_refused_while_finish_unwire_copies_seeds() {
    use crate::database::test_helpers::seed_legacy_unprotected_hd_wallet_row;

    let (ctx, sender, _tmp) = offline_testnet_context();
    let seed = crate::test_support::keys::seed();
    let seed_hash: WalletSeedHash = crate::model::wallet::ClosedKeyItem::compute_seed_hash(&seed);
    let epk = legacy_master_epk_bytes(&seed);
    seed_legacy_unprotected_hd_wallet_row(
        &ctx.db,
        &seed_hash,
        &seed,
        &epk,
        "FinishUnwire race wallet",
        Network::Testnet,
    )
    .expect("insert legacy wallet row");

    ctx.ensure_wallet_backend(sender)
        .await
        .expect("wire backend");
    let backend = ctx.wallet_backend().expect("backend wired");
    let store = ctx.secret_store();
    let view = WalletSeedView::new(&store);

    let pause = ctx.set_finish_unwire_seed_copy_test_pause();
    let migration = {
        let ctx = Arc::clone(&ctx);
        tokio::spawn(async move { crate::backend_task::migration::finish_unwire::run(&ctx).await })
    };
    // FinishUnwire has copied the legacy seed envelope and has not copied WalletMeta yet.
    tokio::time::timeout(std::time::Duration::from_secs(30), pause.wait())
        .await
        .expect("finish_unwire paused after seed copy");

    let refused = ctx.clear_network_database().await;
    let seed_kept = view.contains(&seed_hash).expect("vault read");

    tokio::time::timeout(std::time::Duration::from_secs(30), pause.wait())
        .await
        .expect("release finish_unwire");
    let migrated = tokio::time::timeout(std::time::Duration::from_secs(30), migration)
        .await
        .expect("finish_unwire finishes")
        .expect("finish_unwire task")
        .expect("finish_unwire succeeds");

    assert!(
        !(refused.is_ok() && seed_kept),
        "a Clear reported complete must leave no migrated seed behind"
    );
    assert!(
        matches!(refused, Err(TaskError::WalletDataClearShieldedBusy { .. })),
        "Clear must be refused while FinishUnwire copies seeds: {refused:?}"
    );
    assert!(seed_kept, "a refused Clear deletes nothing");
    assert!(migrated, "FinishUnwire migrated the legacy wallet");

    let _ = ctx.subtasks.shutdown_async().await;
    // Wait for the detached post-migration DAPI refresh to release `prepare_gate`.
    drop(
        tokio::time::timeout(std::time::Duration::from_secs(30), ctx.lock_prepare_gate())
            .await
            .expect("prepare_gate released after FinishUnwire"),
    );
    ctx.clear_network_database()
        .await
        .expect("clear after FinishUnwire");
    assert!(
        !view.contains(&seed_hash).expect("vault read"),
        "second Clear leaves no copy of the migrated seed"
    );
    assert!(
        WalletMetaView::new(&ctx.app_kv())
            .get(Network::Testnet, &seed_hash)
            .is_none(),
        "second Clear removes migrated wallet metadata"
    );
    backend.shutdown().await;
}

/// While Clear Database holds `prepare_gate`, `FinishUnwire` must wait until
/// Clear completes instead of copying legacy seeds concurrently.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn finish_unwire_waits_while_clear_database_runs() {
    use crate::database::test_helpers::seed_legacy_unprotected_hd_wallet_row;

    let (ctx, sender, _tmp) = offline_testnet_context();
    let seed = crate::test_support::keys::seed();
    let seed_hash: WalletSeedHash = crate::model::wallet::ClosedKeyItem::compute_seed_hash(&seed);
    let epk = legacy_master_epk_bytes(&seed);
    seed_legacy_unprotected_hd_wallet_row(
        &ctx.db,
        &seed_hash,
        &seed,
        &epk,
        "FinishUnwire wait wallet",
        Network::Testnet,
    )
    .expect("insert legacy wallet row");

    ctx.ensure_wallet_backend(sender)
        .await
        .expect("wire backend");
    let backend = ctx.wallet_backend().expect("backend wired");
    let store = ctx.secret_store();
    let view = WalletSeedView::new(&store);

    let pause = backend.set_clear_test_pause();
    let clear = {
        let ctx = Arc::clone(&ctx);
        tokio::spawn(async move { ctx.clear_network_database().await })
    };
    tokio::time::timeout(std::time::Duration::from_secs(30), pause.wait())
        .await
        .expect("clear acquired admission");

    let gate_held_by_clear = ctx.try_lock_prepare_gate().is_err();
    let gate_wait = ctx.set_finish_unwire_gate_wait_test_signal();
    let migration = {
        let ctx = Arc::clone(&ctx);
        tokio::spawn(async move { crate::backend_task::migration::finish_unwire::run(&ctx).await })
    };
    let reached_gate_wait = if gate_held_by_clear {
        tokio::time::timeout(std::time::Duration::from_secs(30), gate_wait)
            .await
            .is_ok_and(|res| res.is_ok())
    } else {
        false
    };
    let seed_written_during_clear = view.contains(&seed_hash).expect("vault read");
    let finished_during_clear = migration.is_finished();

    // Release Clear before any assertion so a failure cannot hang CI.
    tokio::time::timeout(std::time::Duration::from_secs(30), pause.wait())
        .await
        .expect("release clear");
    clear.await.expect("clear task").expect("clear wallet data");
    tokio::time::timeout(std::time::Duration::from_secs(30), migration)
        .await
        .expect("finish_unwire completes after clear")
        .expect("finish_unwire task")
        .expect("finish_unwire ok");

    assert!(
        gate_held_by_clear,
        "Clear Database must hold prepare_gate while running"
    );
    assert!(
        reached_gate_wait,
        "FinishUnwire must reach and wait on prepare_gate while Clear Database runs"
    );
    assert!(
        !finished_during_clear,
        "FinishUnwire must wait while Clear Database holds prepare_gate"
    );
    assert!(
        !seed_written_during_clear,
        "FinishUnwire must not write seeds while Clear Database runs"
    );
    let _ = ctx.subtasks.shutdown_async().await;
    backend.shutdown().await;
}

#[cfg(any(feature = "mcp", feature = "cli"))]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn headless_shielded_init_requests_admission_before_opening_a_session() {
    use futures::FutureExt;

    let (ctx, sender, _tmp) = offline_testnet_context();
    ctx.ensure_wallet_backend(sender)
        .await
        .expect("wire backend");
    let backend = ctx.wallet_backend().expect("backend wired");
    let exclusion = backend
        .try_exclude_shielded_operations()
        .expect("idle backend");
    let requests = backend.shielded_admission_requests();
    let absent_wallet = [0; 32];
    assert!(
        backend
            .ensure_shielded_bound_jit(&absent_wallet)
            .now_or_never()
            .is_none()
    );
    assert_eq!(backend.shielded_admission_requests(), requests + 1);
    drop(exclusion);
    backend.shutdown().await;
}

/// While Clear Database excludes shielded operations, every DET shielded
/// payment must wait for admission instead of running alongside the wipe.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shielded_payments_wait_while_clear_database_excludes_them() {
    let (ctx, sender, _tmp) = offline_testnet_context();
    ctx.ensure_wallet_backend(sender)
        .await
        .expect("ensure_wallet_backend should succeed offline");
    let backend = ctx.wallet_backend().expect("backend wired");
    let wallet = crate::model::wallet::Wallet::new_from_seed(
        crate::test_support::keys::seed(),
        Network::Testnet,
        None,
        None,
    )
    .expect("build wallet");
    let seed_hash = wallet.seed_hash();
    let path_index =
        crate::wallet_backend::PlatformPathIndex::from_wallet(&wallet, Network::Testnet);
    let orchard_keys = platform_wallet::wallet::shielded::OrchardKeySet::from_seed(
        &crate::test_support::keys::seed(),
        Network::Testnet,
        0,
    )
    .expect("Orchard keys");
    let orchard_raw = orchard_keys.address_at(0).to_raw_address_bytes();
    let recipient = dash_sdk::dpp::address_funds::OrchardAddress::from_raw_bytes(&orchard_raw)
        .expect("Orchard address");

    type Payment =
        std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), TaskError>> + Send>>;
    let payments: Vec<(&str, Payment)> = vec![
        ("shield from an asset lock", {
            let backend = Arc::clone(&backend);
            let funding =
                platform_wallet::wallet::asset_lock::AssetLockFunding::FromWalletBalance {
                    amount_duffs: 100_000,
                    account_index: 0,
                    max_fee_duffs: None,
                };
            Box::pin(async move {
                backend
                    .shield_from_asset_lock(&seed_hash, funding, recipient, 0, None)
                    .await
            })
        }),
        ("shield from a balance", {
            let backend = Arc::clone(&backend);
            Box::pin(async move {
                backend
                    .shield_from_balance(&seed_hash, &path_index, 0, 0, 100_000)
                    .await
            })
        }),
        ("shielded transfer", {
            let backend = Arc::clone(&backend);
            Box::pin(async move {
                backend
                    .shielded_transfer(&seed_hash, 0, &orchard_raw, 100_000, [0; 36])
                    .await
            })
        }),
        ("unshield", {
            let backend = Arc::clone(&backend);
            Box::pin(async move {
                backend
                    .shielded_unshield(&seed_hash, 0, "unused", 100_000)
                    .await
            })
        }),
        ("shielded withdrawal", {
            let backend = Arc::clone(&backend);
            Box::pin(async move {
                backend
                    .shielded_withdraw(&seed_hash, 0, "unused", 100_000, 1)
                    .await
            })
        }),
    ];

    let exclusion = backend
        .try_exclude_shielded_operations()
        .expect("no shielded operation runs yet");
    let mut waiting = Vec::new();
    for (name, payment) in payments {
        let requests_before = backend.shielded_admission_requests();
        let task = tokio::spawn(payment);
        tokio::time::timeout(std::time::Duration::from_secs(30), async {
            while backend.shielded_admission_requests() == requests_before {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("the {name} must ask for shielded admission"));
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert!(
            !task.is_finished(),
            "the {name} must wait while Clear Database excludes shielded operations"
        );
        waiting.push((name, task));
    }
    drop(exclusion);
    for (name, task) in waiting {
        // Only admission matters here: the payment then fails, because the
        // test wallet is not loaded.
        let _outcome = tokio::time::timeout(std::time::Duration::from_secs(30), task)
            .await
            .unwrap_or_else(|_| panic!("the {name} must go on once Clear Database ends"))
            .expect("payment task");
    }
    backend.shutdown().await;
}

/// A shielded bind that already holds its wallet handle and seed when Clear
/// Database starts must make the clear refuse, deleting nothing: otherwise the
/// bind resumes after the shielded reset and writes the wallet's shielded
/// state back while its seed is being deleted.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn clear_network_database_refuses_while_a_shielded_bind_runs() {
    let (ctx, sender, _tmp) = offline_testnet_context();
    let seed = crate::test_support::keys::seed();
    let wallet = crate::model::wallet::Wallet::new_from_seed(seed, Network::Testnet, None, None)
        .expect("build wallet");
    let seed_hash = wallet.seed_hash();
    ctx.register_wallet(wallet, &seed, WalletOrigin::Fresh)
        .expect("register wallet");
    ctx.ensure_wallet_backend(sender)
        .await
        .expect("ensure_wallet_backend should succeed offline");
    let backend = ctx.wallet_backend().expect("backend wired");
    backend
        .register_wallet_from_seed(&seed_hash, &seed, Some(0))
        .await
        .expect("persist upstream wallet");
    let barrier = backend.set_shielded_bind_test_barrier();
    let bind = tokio::spawn({
        let backend = backend.clone();
        async move { backend.ensure_shielded_bound(&seed_hash, &seed).await }
    });
    tokio::time::timeout(std::time::Duration::from_secs(30), barrier.wait())
        .await
        .expect("the bind reaches its pause");

    let result = ctx.clear_network_database().await;
    let seed_kept = WalletSeedView::new(&ctx.secret_store())
        .get_raw(&seed_hash)
        .expect("vault read")
        .is_some();
    let meta_kept = WalletMetaView::new(&ctx.app_kv())
        .get(Network::Testnet, &seed_hash)
        .is_some();
    barrier.wait().await;
    let bind = bind.await.expect("bind task");
    backend.shutdown().await;

    assert!(
        matches!(result, Err(TaskError::WalletDataClearShieldedBusy { .. })),
        "a running shielded bind must stop the clear: {result:?}"
    );
    assert!(
        seed_kept,
        "the seed must not be deleted while the bind runs"
    );
    assert!(
        meta_kept,
        "the wallet record must not be deleted while the bind runs"
    );
    assert!(bind.is_ok(), "the bind finishes once released: {bind:?}");
}

/// A wallet bootstrap registers the wallet upstream and binds its shielded
/// keys as one operation. Clear must not delete the seed while that
/// registration is under way, or the wallet is published and bound afterwards
/// with no saved seed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn clear_network_database_refuses_while_a_wallet_bootstrap_registers() {
    let (ctx, sender, _tmp) = offline_testnet_context();
    ctx.ensure_wallet_backend(sender)
        .await
        .expect("ensure_wallet_backend should succeed offline");
    let backend = ctx.wallet_backend().expect("backend wired");
    let seed = crate::test_support::keys::seed();
    let wallet = crate::model::wallet::Wallet::new_from_seed(seed, Network::Testnet, None, None)
        .expect("build wallet");
    let seed_hash = wallet.seed_hash();
    WalletSeedView::new(&ctx.secret_store())
        .set_raw(&seed_hash, &seed)
        .expect("save the seed");
    let wallet = Arc::new(std::sync::RwLock::new(wallet));
    ctx.wallet_context()
        .insert_test_wallet(seed_hash, Arc::clone(&wallet));

    let pause = backend.set_registration_test_pause();
    let bootstrap = tokio::spawn({
        let ctx = Arc::clone(&ctx);
        async move { ctx.bootstrap_wallet_addresses_jit(&wallet).await }
    });
    tokio::time::timeout(std::time::Duration::from_secs(30), pause.wait())
        .await
        .expect("the bootstrap reaches registration");
    let result = ctx.clear_network_database().await;
    let seed_kept = WalletSeedView::new(&ctx.secret_store())
        .get_raw(&seed_hash)
        .expect("vault read")
        .is_some();
    tokio::time::timeout(std::time::Duration::from_secs(30), pause.wait())
        .await
        .expect("the bootstrap resumes");
    tokio::time::timeout(std::time::Duration::from_secs(30), bootstrap)
        .await
        .expect("the bootstrap finishes")
        .expect("bootstrap task");
    let registered = backend.is_wallet_registered(&seed_hash);
    backend.shutdown().await;

    assert!(
        matches!(result, Err(TaskError::WalletDataClearShieldedBusy { .. })),
        "a running wallet bootstrap must stop the clear: {result:?}"
    );
    assert!(seed_kept, "a refused clear must keep the seed");
    assert!(registered, "the bootstrap finishes its registration");
}

/// A wallet bootstrap that starts while Clear Database runs must not register
/// or bind the cleared wallet once the clear has finished, even though the
/// seed was still saved when it started.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn wallet_bootstrap_started_during_a_clear_does_not_restore_the_wallet() {
    let (ctx, sender, _tmp) = offline_testnet_context();
    ctx.ensure_wallet_backend(sender)
        .await
        .expect("ensure_wallet_backend should succeed offline");
    let backend = ctx.wallet_backend().expect("backend wired");
    let seed = crate::test_support::keys::seed();
    let wallet = crate::model::wallet::Wallet::new_from_seed(seed, Network::Testnet, None, None)
        .expect("build wallet");
    let seed_hash = wallet.seed_hash();
    WalletSeedView::new(&ctx.secret_store())
        .set_raw(&seed_hash, &seed)
        .expect("save the seed");
    WalletMetaView::new(&ctx.app_kv())
        .set(
            Network::Testnet,
            &seed_hash,
            &WalletMeta {
                xpub_encoded: wallet
                    .master_bip44_ecdsa_extended_public_key
                    .encode()
                    .to_vec(),
                ..Default::default()
            },
        )
        .expect("save the wallet record");
    let wallet = Arc::new(std::sync::RwLock::new(wallet));
    ctx.wallet_context()
        .insert_test_wallet(seed_hash, Arc::clone(&wallet));

    let pause = backend.set_clear_test_pause();
    let clear = tokio::spawn({
        let ctx = Arc::clone(&ctx);
        async move { ctx.clear_network_database().await }
    });
    tokio::time::timeout(std::time::Duration::from_secs(30), pause.wait())
        .await
        .expect("the clear reaches its pause");

    let requests_before = backend.shielded_admission_requests();
    let bootstrap = tokio::spawn({
        let ctx = Arc::clone(&ctx);
        async move { ctx.bootstrap_wallet_addresses_jit(&wallet).await }
    });
    tokio::time::timeout(std::time::Duration::from_secs(30), async {
        while backend.shielded_admission_requests() == requests_before {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the bootstrap waits for admission");

    tokio::time::timeout(std::time::Duration::from_secs(30), pause.wait())
        .await
        .expect("the clear resumes");
    let result = tokio::time::timeout(std::time::Duration::from_secs(30), clear)
        .await
        .expect("the clear finishes")
        .expect("clear task");
    tokio::time::timeout(std::time::Duration::from_secs(30), bootstrap)
        .await
        .expect("the bootstrap finishes")
        .expect("bootstrap task");
    let seed_left = WalletSeedView::new(&ctx.secret_store())
        .get_raw(&seed_hash)
        .expect("vault read")
        .is_some();
    let registered = backend.is_wallet_registered(&seed_hash);
    let upstream = backend.upstream_wallet_ids().await;
    backend.shutdown().await;

    assert!(result.is_ok(), "{result:?}");
    assert!(!seed_left, "the clear deletes the seed");
    assert!(
        !registered,
        "the bootstrap must not register the cleared wallet"
    );
    assert!(
        upstream.is_empty(),
        "upstream wallets restored: {upstream:?}"
    );
}

/// Clear Database reports success only once the upstream wallet is removed,
/// while its shielded exclusion still holds.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn clear_network_database_removes_the_upstream_wallet_before_returning() {
    let (ctx, sender, _tmp) = offline_testnet_context();
    let seed = crate::test_support::keys::seed();
    let wallet = crate::model::wallet::Wallet::new_from_seed(seed, Network::Testnet, None, None)
        .expect("build wallet");
    let seed_hash = wallet.seed_hash();
    ctx.register_wallet(wallet, &seed, WalletOrigin::Fresh)
        .expect("register wallet");
    ctx.ensure_wallet_backend(sender)
        .await
        .expect("ensure_wallet_backend should succeed offline");
    let backend = ctx.wallet_backend().expect("backend wired");
    backend
        .register_wallet_from_seed(&seed_hash, &seed, Some(0))
        .await
        .expect("persist upstream wallet");
    assert!(!backend.upstream_wallet_ids().await.is_empty());

    let result = ctx.clear_network_database().await;
    let remaining = backend.upstream_wallet_ids().await;
    backend.shutdown().await;

    assert!(result.is_ok(), "{result:?}");
    assert!(remaining.is_empty(), "upstream wallets left: {remaining:?}");
}

/// Removing a wallet cascades to the identities it owns and drops their
/// stored records, which are the only list of their vault keys. Clear must
/// delete those keys first, so a wallet-owned identity's vaulted key (kept
/// outside any retained-import inventory) does not survive the clear.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn clear_network_database_wipes_keys_of_a_wallet_owned_identity() {
    use crate::model::qualified_identity::encrypted_key_storage::{KeyStorage, PrivateKeyData};
    use crate::model::qualified_identity::qualified_identity_public_key::QualifiedIdentityPublicKey;
    use crate::model::qualified_identity::{
        IdentityStatus, IdentityType, PrivateKeyTarget, QualifiedIdentity,
    };
    use crate::wallet_backend::IdentityKeyView;
    use dash_sdk::dpp::identity::Identity;
    use dash_sdk::dpp::identity::identity_public_key::accessors::v0::IdentityPublicKeyGettersV0;
    use dash_sdk::dpp::version::PlatformVersion;
    use dash_sdk::platform::{Identifier, IdentityPublicKey};
    use std::collections::BTreeMap;

    let (ctx, sender, _tmp) = offline_testnet_context();
    let seed = crate::test_support::keys::seed();
    let wallet = crate::model::wallet::Wallet::new_from_seed(seed, Network::Testnet, None, None)
        .expect("build wallet");
    let seed_hash = wallet.seed_hash();
    ctx.register_wallet(wallet, &seed, WalletOrigin::Fresh)
        .expect("register wallet");
    ctx.ensure_wallet_backend(sender)
        .await
        .expect("ensure_wallet_backend should succeed offline");
    let backend = ctx.wallet_backend().expect("backend wired");
    backend
        .register_wallet_from_seed(&seed_hash, &seed, Some(0))
        .await
        .expect("persist upstream wallet");

    let pv = PlatformVersion::latest();
    let key = IdentityPublicKey::random_key(1, Some(1), pv);
    let key_id = key.id();
    let mut private_keys = KeyStorage::default();
    private_keys.insert_at(
        (PrivateKeyTarget::PrivateKeyOnMainIdentity, key_id),
        (
            QualifiedIdentityPublicKey::from(key),
            PrivateKeyData::Clear(crate::test_support::keys::secret_bytes()),
        ),
    );
    let identity_id = Identifier::from([0x44u8; 32]);
    let identity = Identity::create_basic_identity(identity_id, pv).expect("basic identity");
    let qi = QualifiedIdentity {
        identity,
        associated_voter_identity: None,
        associated_operator_identity: None,
        associated_owner_key_id: None,
        identity_type: IdentityType::User,
        alias: None,
        private_keys,
        dpns_names: vec![],
        associated_wallets: BTreeMap::new(),
        secret_access: None,
        wallet_index: Some(0),
        top_ups: BTreeMap::new(),
        status: IdentityStatus::Active,
        network: Network::Testnet,
    };
    ctx.insert_local_qualified_identity(&qi, &None)
        .expect("persist local identity");
    backend
        .ensure_identity_managed(&seed_hash, &qi.identity, 0)
        .await
        .expect("the wallet owns the identity upstream");

    let store = ctx.secret_store();
    let view = IdentityKeyView::new(&store, identity_id.to_buffer());
    assert!(
        view.get(&PrivateKeyTarget::PrivateKeyOnMainIdentity, key_id)
            .expect("vault read before clear")
            .is_some(),
        "precondition: the identity private key is in the vault before clear"
    );

    let result = ctx.clear_network_database().await;
    let key_left = view
        .get(&PrivateKeyTarget::PrivateKeyOnMainIdentity, key_id)
        .expect("vault read after clear")
        .is_some();
    backend.shutdown().await;

    assert!(result.is_ok(), "{result:?}");
    assert!(
        !key_left,
        "the wallet-owned identity's vault key must be deleted"
    );
}

/// Run Clear Database with a failing shielded reset, set up by `fail`, over a
/// wallet registered upstream, a stored identity with a vaulted key and an
/// upgrade backup, and assert that none of it was deleted. Returns the error.
async fn clear_with_failing_shielded_reset(
    fail: impl FnOnce(&crate::wallet_backend::WalletBackend),
) -> TaskError {
    use crate::model::qualified_identity::encrypted_key_storage::{KeyStorage, PrivateKeyData};
    use crate::model::qualified_identity::qualified_identity_public_key::QualifiedIdentityPublicKey;
    use crate::model::qualified_identity::{
        IdentityStatus, IdentityType, PrivateKeyTarget, QualifiedIdentity,
    };
    use crate::wallet_backend::IdentityKeyView;
    use dash_sdk::dpp::identity::Identity;
    use dash_sdk::dpp::identity::identity_public_key::accessors::v0::IdentityPublicKeyGettersV0;
    use dash_sdk::dpp::version::PlatformVersion;
    use dash_sdk::platform::{Identifier, IdentityPublicKey};
    use std::collections::BTreeMap;

    let (ctx, sender, _tmp) = offline_testnet_context();
    let seed = crate::test_support::keys::seed();
    let wallet = crate::model::wallet::Wallet::new_from_seed(seed, Network::Testnet, None, None)
        .expect("build wallet");
    let seed_hash = wallet.seed_hash();
    ctx.register_wallet(wallet, &seed, WalletOrigin::Fresh)
        .expect("register wallet");
    ctx.ensure_wallet_backend(sender)
        .await
        .expect("ensure_wallet_backend should succeed offline");
    let backend = ctx.wallet_backend().expect("backend wired");
    backend
        .register_wallet_from_seed(&seed_hash, &seed, Some(0))
        .await
        .expect("persist upstream wallet");

    let pv = PlatformVersion::latest();
    let key = IdentityPublicKey::random_key(1, Some(1), pv);
    let key_id = key.id();
    let mut private_keys = KeyStorage::default();
    private_keys.insert_at(
        (PrivateKeyTarget::PrivateKeyOnMainIdentity, key_id),
        (
            QualifiedIdentityPublicKey::from(key),
            PrivateKeyData::Clear(crate::test_support::keys::secret_bytes()),
        ),
    );
    let identity_id = Identifier::from([0x55u8; 32]);
    let qi = QualifiedIdentity {
        identity: Identity::create_basic_identity(identity_id, pv).expect("basic identity"),
        associated_voter_identity: None,
        associated_operator_identity: None,
        associated_owner_key_id: None,
        identity_type: IdentityType::User,
        alias: None,
        private_keys,
        dpns_names: vec![],
        associated_wallets: BTreeMap::new(),
        secret_access: None,
        wallet_index: None,
        top_ups: BTreeMap::new(),
        status: IdentityStatus::Active,
        network: Network::Testnet,
    };
    ctx.insert_local_qualified_identity(&qi, &None)
        .expect("persist local identity");
    let backup = ctx
        .data_dir()
        .join("det-testnet.sqlite.platform-67d4ef3-backup-fixture.sqlite");
    std::fs::write(&backup, b"old wallet history").unwrap();
    fail(&backend);

    let result = ctx.clear_network_database().await;

    let seed_kept = WalletSeedView::new(&ctx.secret_store())
        .get_raw(&seed_hash)
        .expect("vault read")
        .is_some();
    let meta_kept = WalletMetaView::new(&ctx.app_kv())
        .get(Network::Testnet, &seed_hash)
        .is_some();
    let wallet_loaded = ctx.wallet_context().has_hd_wallets();
    let upstream_kept =
        backend.is_wallet_registered(&seed_hash) && !backend.upstream_wallet_ids().await.is_empty();
    let identity_kept = ctx.local_identity_ids().expect("list identities") == vec![identity_id];
    let identity_key_kept = IdentityKeyView::new(&ctx.secret_store(), identity_id.to_buffer())
        .get(&PrivateKeyTarget::PrivateKeyOnMainIdentity, key_id)
        .expect("identity vault read")
        .is_some();
    let backup_kept = backup.exists();
    backend.shutdown().await;

    assert!(seed_kept, "the seed must not be deleted");
    assert!(meta_kept, "the wallet record must not be deleted");
    assert!(wallet_loaded, "the wallet must stay loaded");
    assert!(upstream_kept, "the upstream wallet must not be removed");
    assert!(identity_kept, "the identity must stay listed");
    assert!(identity_key_kept, "the identity key must not be deleted");
    assert!(backup_kept, "the upgrade backup must not be deleted");
    result.expect_err("a failed shielded reset must stop the clear")
}

/// Upstream keeps the shielded notes when the commitment-tree reset fails and
/// the caller must keep its own data: Clear Database stops before deleting
/// anything and says the shielded data may be partly reset.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn clear_network_database_deletes_nothing_when_the_commitment_tree_reset_fails() {
    let error = clear_with_failing_shielded_reset(|backend| {
        backend.set_clear_shielded_test_error(
            platform_wallet::error::PlatformWalletError::ShieldedStoreError(
                "reset_commitment_tree failed: disk I/O error".into(),
            ),
        )
    })
    .await;
    assert!(
        matches!(error, TaskError::WalletDataClearShieldedResetFailed { .. }),
        "{error:?}"
    );
}

/// A subwallet purge fails after the tree was reset: still nothing of DET's is
/// deleted, and the error does not claim that nothing was cleared.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn clear_network_database_deletes_nothing_when_the_subwallet_purge_fails() {
    let error = clear_with_failing_shielded_reset(|backend| {
        backend.set_clear_shielded_test_error(
            platform_wallet::error::PlatformWalletError::ShieldedStoreError(
                "purge_all_subwallets failed: database is locked".into(),
            ),
        )
    })
    .await;
    assert!(
        matches!(error, TaskError::WalletDataClearShieldedResetFailed { .. }),
        "{error:?}"
    );
    assert!(!error.to_string().contains("nothing was"), "{error}");
}

/// Without a shielded coordinator the shielded store cannot be reset, so
/// Clear Database deletes nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn clear_network_database_deletes_nothing_without_a_shielded_coordinator() {
    let error = clear_with_failing_shielded_reset(|backend| {
        backend.set_clear_shielded_test_coordinator_missing()
    })
    .await;
    assert!(
        matches!(error, TaskError::WalletDataClearShieldedUnavailable { .. }),
        "{error:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn clear_network_database_shielded_store_failure_explains_manual_recovery() {
    let (ctx, sender, _tmp) = offline_testnet_context();
    ctx.ensure_wallet_backend(sender)
        .await
        .expect("wire backend");
    let backend = ctx.wallet_backend().expect("backend wired");
    let path = ctx.data_dir().join("det-testnet-shielded.sqlite");
    backend.set_clear_shielded_test_error(
        platform_wallet::error::PlatformWalletError::ShieldedStoreError(
            "database disk image is malformed".into(),
        ),
    );
    let reset_failure = ctx
        .clear_network_database()
        .await
        .expect_err("reset failed");
    backend.set_clear_shielded_test_coordinator_missing();
    let unavailable = ctx
        .clear_network_database()
        .await
        .expect_err("store unavailable");
    backend.shutdown().await;

    for error in [reset_failure, unavailable] {
        let message = error.to_string();
        assert!(message.contains(&path.display().to_string()), "{message}");
        let (before_deletion, after_deletion) = message
            .split_once("Delete the file and those matching files manually")
            .unwrap_or_else(|| panic!("missing backup and deletion advice: {message}"));
        let mut before = before_deletion;
        for step in [
            "wait at least 15 minutes after your most recent shielded payment, transfer, unshield or withdrawal",
            "including those to your own wallets",
            "close the app",
            "back up the file together with any matching files ending in -wal, -shm, or -journal",
        ] {
            before = before
                .split_once(step)
                .unwrap_or_else(|| panic!("missing or out of order: {step:?} in {message}"))
                .1;
        }
        assert!(after_deletion.contains("sync again"), "{message}");
        let mut remaining = after_deletion;
        for step in [
            "then check your shielded balances to confirm the rebuild",
            "clear your data again",
            "Do not repeat a payment that arrived",
            "do not resend one you are unsure about based on the balance alone",
        ] {
            remaining = remaining
                .split_once(step)
                .unwrap_or_else(|| panic!("missing or out of order: {step:?} in {message}"))
                .1;
        }
    }
}

/// A shielded sync pass that does not stop in time makes upstream refuse the
/// reset: nothing is deleted and the user waits for it to finish.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn clear_network_database_deletes_nothing_when_shielded_sync_does_not_stop() {
    let error = clear_with_failing_shielded_reset(|backend| {
        backend.set_clear_shielded_test_error(
            platform_wallet::error::PlatformWalletError::ShutdownIncomplete(
                "shielded sync pass did not drain".into(),
            ),
        )
    })
    .await;
    assert!(
        matches!(error, TaskError::WalletDataClearShieldedBusy { .. }),
        "{error:?}"
    );
}

/// A shielded operation in flight makes upstream refuse the reset: nothing is
/// deleted and the user waits for it to finish.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn clear_network_database_deletes_nothing_while_a_shielded_operation_holds_upstream() {
    let error = clear_with_failing_shielded_reset(|backend| {
        backend.set_clear_shielded_test_error(
            platform_wallet::error::PlatformWalletError::ShieldedOperationInProgress,
        )
    })
    .await;
    assert!(
        matches!(error, TaskError::WalletDataClearShieldedBusy { .. }),
        "{error:?}"
    );
}

/// A legacy shielded-file removal failure must not skip upgrade-backup removal:
/// the backups copy the wallet data being cleared, and the failure still makes
/// the clear incomplete.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn clear_network_database_removes_backups_when_legacy_shielded_cleanup_fails() {
    let (ctx, sender, _tmp) = offline_testnet_context();
    ctx.ensure_wallet_backend(sender)
        .await
        .expect("ensure_wallet_backend should succeed offline");
    let backend = ctx.wallet_backend().expect("backend wired");
    // A directory at a legacy file path makes its unlink fail.
    let blocker = backend.spv_storage_dir().join("det-shielded.sqlite");
    std::fs::create_dir_all(blocker.join("occupied")).unwrap();
    let backup = ctx
        .data_dir()
        .join("det-testnet.sqlite.platform-67d4ef3-backup-fixture.sqlite");
    std::fs::write(&backup, b"old wallet history").unwrap();
    let shared = ctx
        .data_dir()
        .join("det-app.sqlite.platform-67d4ef3-backup-fixture.sqlite");
    std::fs::write(&shared, b"all networks' app data").unwrap();

    let result = ctx.clear_network_database().await;

    backend.shutdown().await;
    assert!(!backup.exists(), "upgrade backups must still be removed");
    assert!(
        shared.exists(),
        "the shared app database's backups are left to retention"
    );
    match result {
        Err(TaskError::WalletDataClearIncomplete {
            failed,
            first_error,
        }) => {
            assert_eq!(failed, 1, "the legacy cleanup should be the only failure");
            assert!(
                matches!(*first_error, TaskError::FileSystem { .. }),
                "the aggregate must preserve the legacy cleanup error: {first_error:?}"
            );
        }
        other => panic!("legacy cleanup failure must make clear incomplete: {other:?}"),
    }
}

/// Clear-all must fail before changing any state when the wallet backend is
/// unavailable, because persisted secrets from an earlier run may still exist.
#[tokio::test]
async fn clear_network_database_refuses_unwired_backend_without_partial_wipe() {
    let (ctx, _sender, _tmp) = offline_testnet_context();
    let seed = crate::test_support::keys::seed();
    let wallet = crate::model::wallet::Wallet::new_from_seed(seed, Network::Testnet, None, None)
        .expect("build wallet");
    let seed_hash = wallet.seed_hash();
    ctx.register_wallet(wallet, &seed, WalletOrigin::Fresh)
        .expect("persist wallet before backend wiring");

    let result = ctx.clear_network_database().await;

    assert!(
        matches!(result, Err(TaskError::WalletDataClearUnavailable)),
        "clear-all must return the dedicated clear-unavailable error"
    );
    assert!(
        ctx.wallet_context().contains_hd(&seed_hash),
        "a refused clear must not partially remove the in-memory wallet"
    );
    assert!(
        WalletMetaView::new(&ctx.app_kv())
            .get(Network::Testnet, &seed_hash)
            .is_some(),
        "a refused clear must preserve wallet metadata for a later retry"
    );
    assert!(
        WalletSeedView::new(&ctx.secret_store())
            .get_raw(&seed_hash)
            .expect("vault read after refused clear")
            .is_some(),
        "a refused clear must preserve the seed so the caller can retry safely"
    );
}

/// F131 — locking a wallet must wipe the session-cached seed. Before the
/// fix `handle_wallet_locked` was an empty no-op, so after an
/// `UntilAppClose` unlock the plaintext seed stayed resident and the wallet
/// kept signing with no prompt despite being "locked".
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lock_wipes_session_cached_seed() {
    let (ctx, sender, _tmp) = offline_testnet_context();
    ctx.ensure_wallet_backend(sender)
        .await
        .expect("ensure_wallet_backend should succeed offline");

    let seed = crate::test_support::keys::seed();
    let wallet = crate::model::wallet::Wallet::new_from_seed(seed, Network::Testnet, None, None)
        .expect("build wallet");
    let seed_hash = wallet.seed_hash();
    let (_seed_hash, wallet_arc) = ctx
        .register_wallet(wallet, &seed, WalletOrigin::Fresh)
        .expect("register wallet");

    let backend = ctx.wallet_backend().expect("backend wired");
    let scope = crate::wallet_backend::SecretScope::HdSeed { seed_hash };

    // Promote the seed into the session cache (what an UntilAppClose unlock
    // leaves behind).
    let held = zeroize::Zeroizing::new(seed);
    backend.secret_access().remember_session(
        &scope,
        crate::wallet_backend::SecretPlaintext::HdSeed(&held),
        crate::wallet_backend::RememberPolicy::UntilAppClose,
    );
    assert!(
        backend.secret_access().is_session_cached(&scope),
        "precondition: the seed is session-cached before the lock"
    );

    ctx.handle_wallet_locked(&wallet_arc);

    assert!(
        !backend.secret_access().is_session_cached(&scope),
        "locking must wipe the session-cached seed"
    );

    backend.shutdown().await;
}

/// F62 — when the seed-envelope vault write fails, `register_wallet` must
/// FAIL CLOSED: return `Err` and NOT keep the wallet. The envelope is the
/// encrypted seed the W2 cold-boot bridge re-registers from, so silently
/// keeping an in-session wallet whose seed was never saved would lose the
/// wallet and its funds at the next launch. Before the fix the envelope
/// write was best-effort (warn + Ok), so the wallet was kept regardless.
///
/// Induces the write failure permission-free by replacing the vault file
/// with a directory: the store's atomic `persist` rename onto a directory
/// path fails deterministically (root cannot bypass this).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[expect(
    clippy::disallowed_methods,
    reason = "test fixture setup/teardown outside any production deletion path"
)]
async fn register_wallet_fails_closed_when_seed_envelope_write_fails() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let (ctx, _sender) = offline_testnet_context_at(temp_dir.path());

    // Replace the resident vault file with a directory so the next vault
    // write (the atomic persist rename) fails.
    let vault_path = temp_dir.path().join("secrets").join("det-secrets.pwsvault");
    std::fs::remove_file(&vault_path).expect("remove vault file");
    std::fs::create_dir(&vault_path).expect("plant directory at vault path");

    let seed = crate::test_support::keys::seed();
    let wallet = crate::model::wallet::Wallet::new_from_seed(seed, Network::Testnet, None, None)
        .expect("build wallet");
    let seed_hash = wallet.seed_hash();

    let result = ctx.register_wallet(wallet, &seed, WalletOrigin::Fresh);
    assert!(
        result.is_err(),
        "register_wallet must fail closed when the seed envelope cannot be saved"
    );
    assert!(
        !ctx.wallet_context().contains_hd(&seed_hash),
        "a wallet whose seed was not saved must not be kept in memory"
    );
    assert!(
        !ctx.has_wallet.load(Ordering::Relaxed),
        "has_wallet must not flip true when registration fails closed"
    );
}

/// When the wallet-meta sidecar write fails, `register_wallet`
/// must FAIL CLOSED: return `Err` and NOT keep the wallet. Cold-boot
/// hydration (`hydrate_wallets_for_network`) enumerates ONLY the meta
/// sidecar — the wallet context's HD registry is rebuilt solely from `WalletMetaView::list`.
/// A wallet whose seed envelope was saved but whose meta row is missing is
/// never hydrated, so its funds become unreachable with no self-heal (there
/// is no upstream→meta reconstruction path). Both sidecars are required, so
/// the meta write must be fail-closed just like the seed-envelope write.
///
/// Induces the meta-write failure permission-free by dropping the
/// `meta_global` table from `det-app.sqlite` (which backs `app_kv`) through
/// a second connection: the next `WalletMetaView::set` upsert errors with
/// "no such table", deterministically, with no filesystem race.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn register_wallet_fails_closed_when_wallet_meta_write_fails() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let (ctx, _sender) = offline_testnet_context_at(temp_dir.path());

    // Drop the table the wallet-meta sidecar upserts into, so the next
    // `WalletMetaView::set` fails. The persister holds its own connection;
    // a second connection to the same file is enough to drop the shared
    // schema object.
    {
        let meta_db = temp_dir.path().join("det-app.sqlite");
        let conn = rusqlite::Connection::open(&meta_db).expect("open det-app.sqlite second handle");
        conn.execute("DROP TABLE meta_global", [])
            .expect("drop meta_global to force the wallet-meta write to fail");
    }

    let seed = crate::test_support::keys::seed();
    let wallet = crate::model::wallet::Wallet::new_from_seed(seed, Network::Testnet, None, None)
        .expect("build wallet");
    let seed_hash = wallet.seed_hash();

    let result = ctx.register_wallet(wallet, &seed, WalletOrigin::Fresh);
    assert!(
        result.is_err(),
        "register_wallet must fail closed when the wallet-meta sidecar cannot be saved"
    );
    assert!(
        !ctx.wallet_context().contains_hd(&seed_hash),
        "a wallet with no meta row must not be kept in memory (it would never hydrate)"
    );
    assert!(
        !ctx.has_wallet.load(Ordering::Relaxed),
        "has_wallet must not flip true when registration fails closed"
    );
}

/// An overlong alias is pure input validation and MUST be rejected BEFORE any
/// secret-critical write. Otherwise a meta-write-time rejection lands AFTER
/// `write_seed_envelope`, orphaning the encrypted seed (no meta row → never
/// hydrated, no cleanup path). Mirrors the single-key import path, which
/// already validates before writing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn register_wallet_rejects_overlong_alias_before_seed_write() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let (ctx, _sender) = offline_testnet_context_at(temp_dir.path());

    let seed = crate::test_support::keys::seed();
    let wallet = crate::model::wallet::Wallet::new_from_seed(
        seed,
        Network::Testnet,
        Some("w".repeat(65)),
        None,
    )
    .expect("build wallet");
    let seed_hash = wallet.seed_hash();

    let result = ctx.register_wallet(wallet, &seed, WalletOrigin::Fresh);
    assert!(
        matches!(result, Err(TaskError::InvalidWalletAliasLength { .. })),
        "an overlong alias must be rejected before any seed write"
    );
    assert!(
        WalletSeedView::new(&ctx.secret_store())
            .get_raw(&seed_hash)
            .expect("read raw seed")
            .is_none(),
        "no seed material must survive a rejected HD registration (orphaned secret)"
    );
    assert!(
        !ctx.wallet_context().contains_hd(&seed_hash),
        "a rejected wallet must not be kept in memory"
    );
    assert!(
        !ctx.has_wallet.load(Ordering::Relaxed),
        "has_wallet must not flip true when registration is rejected"
    );
}

/// Build an unprotected testnet HD wallet from a repeated seed byte.
fn hd_wallet_with_alias(seed_byte: u8, alias: Option<&str>) -> ([u8; 64], Wallet) {
    let seed = crate::test_support::keys::labelled_seed(
        "context::wallet_lifecycle::tests::hd_wallet_with_alias",
        seed_byte.into(),
    );
    let wallet = Wallet::new_from_seed(seed, Network::Testnet, alias.map(str::to_owned), None)
        .expect("build wallet");
    (seed, wallet)
}

/// A blank (or missing) alias becomes the smallest unused "Wallet N" — not
/// `count + 1`, which would collide with an existing "Wallet 3" here — and the
/// resolved name is what gets persisted.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn register_wallet_blank_alias_takes_smallest_unused_default_name() {
    let (ctx, _sender, _tmp) = offline_testnet_context();
    for (seed_byte, alias) in [(0x61, None), (0x62, Some("Wallet 3"))] {
        let (seed, wallet) = hd_wallet_with_alias(seed_byte, alias);
        ctx.register_wallet(wallet, &seed, WalletOrigin::Fresh)
            .expect("register existing wallet");
    }

    let (seed, wallet) = hd_wallet_with_alias(0x63, Some(" \u{200B} "));
    let (seed_hash, wallet_arc) = ctx
        .register_wallet(wallet, &seed, WalletOrigin::Fresh)
        .expect("register blank-named wallet");

    assert_eq!(
        ctx.wallet_context()
            .hd_alias(&wallet_arc.read_recover().seed_hash())
            .as_deref(),
        Some("Wallet 2")
    );
    assert_eq!(
        WalletMetaView::new(&ctx.app_kv)
            .get(Network::Testnet, &seed_hash)
            .expect("meta row")
            .alias,
        "Wallet 2",
        "the resolved default name must be persisted"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn register_wallet_cleans_the_alias() {
    let (ctx, _sender, _tmp) = offline_testnet_context();
    let (seed, wallet) = hd_wallet_with_alias(0x61, Some("  \u{202E}Savings\u{FEFF} "));

    let (_, wallet_arc) = ctx
        .register_wallet(wallet, &seed, WalletOrigin::Fresh)
        .expect("register");

    assert_eq!(
        ctx.wallet_context()
            .hd_alias(&wallet_arc.read_recover().seed_hash())
            .as_deref(),
        Some("Savings")
    );
}

/// A name another HD wallet already uses is rejected before any
/// secret-critical write, so fund-moving tools can never be handed two wallets
/// under one name.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn register_wallet_rejects_alias_used_by_another_wallet_before_seed_write() {
    let (ctx, _sender, _tmp) = offline_testnet_context();
    let (seed, wallet) = hd_wallet_with_alias(0x61, Some("Savings"));
    ctx.register_wallet(wallet, &seed, WalletOrigin::Fresh)
        .expect("register first wallet");

    let (seed, wallet) = hd_wallet_with_alias(0x62, Some("Savings "));
    let seed_hash = wallet.seed_hash();
    let result = ctx.register_wallet(wallet, &seed, WalletOrigin::Fresh);

    assert!(
        matches!(result, Err(TaskError::WalletAliasAlreadyUsed { .. })),
        "a duplicate name must be rejected"
    );
    assert!(
        WalletSeedView::new(&ctx.secret_store())
            .get_raw(&seed_hash)
            .expect("read raw seed")
            .is_none(),
        "no seed material may be written for a rejected registration"
    );
    assert!(!ctx.wallet_context().contains_hd(&seed_hash));
}

/// Re-importing a wallet is reported as a re-import, not as a name conflict
/// with itself.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn register_wallet_reimport_reports_already_imported() {
    let (ctx, _sender, _tmp) = offline_testnet_context();
    let (seed, wallet) = hd_wallet_with_alias(0x61, Some("Savings"));
    ctx.register_wallet(wallet, &seed, WalletOrigin::Fresh)
        .expect("register first time");

    let (seed, wallet) = hd_wallet_with_alias(0x61, Some("Savings"));
    let result = ctx.register_wallet(wallet, &seed, WalletOrigin::Imported);

    assert!(
        matches!(
            &result,
            Err(TaskError::WalletAlreadyImported { alias }) if alias.as_deref() == Some("Savings")
        ),
        "a re-import must be reported as such and name the existing wallet"
    );
}

/// Build a valid BIP44 account-0 master xpub (testnet) for a legacy wallet row.
fn legacy_master_epk_bytes(seed: &[u8; 64]) -> Vec<u8> {
    crate::database::test_helpers::legacy_master_epk_bytes(seed, Network::Testnet)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn malformed_legacy_envelope_does_not_block_healthy_wallet_hydration() {
    use crate::model::wallet::alias::AliasSource;
    use crate::model::wallet::meta::{WalletMeta, WalletMetaV1};
    use crate::wallet_backend::single_key::SingleKeyView;
    use crate::wallet_backend::{DetScope, wallet_meta};
    use platform_wallet_storage::secrets::{SecretBytes, WalletId};

    let (ctx, sender, _tmp) = offline_testnet_context();
    let store = ctx.secret_store();
    let seeds = WalletSeedView::new(&store);
    let seed = std::array::from_fn(|_| rand::random::<u8>());
    let healthy_hash = crate::model::wallet::ClosedKeyItem::compute_seed_hash(&seed);
    let xpub_encoded = legacy_master_epk_bytes(&seed);
    seeds.set_raw(&healthy_hash, &seed).unwrap();
    WalletMetaView::new(&ctx.app_kv())
        .set_migrated(
            ctx.network,
            &healthy_hash,
            &WalletMeta {
                alias: "Healthy HD".into(),
                xpub_encoded: xpub_encoded.clone(),
                ..Default::default()
            },
        )
        .unwrap();

    let malformed_hash = rand::random::<[u8; 32]>();
    ctx.app_kv()
        .put(
            DetScope::Global,
            &wallet_meta::key_for(ctx.network, &malformed_hash),
            &WalletMetaV1 {
                alias: "Damaged legacy wallet".into(),
                xpub_encoded,
                ..Default::default()
            },
        )
        .unwrap();
    store
        .set(
            &WalletId::from(malformed_hash),
            crate::wallet_backend::wallet_seed_store::ENVELOPE_LABEL,
            &SecretBytes::from_slice(&[1]),
        )
        .unwrap();
    assert!(seeds.legacy_envelope_get(&malformed_hash).is_err());

    let index = crate::wallet_backend::wallet_context::WalletContext::default();
    let key = dash_sdk::dpp::dashcore::PrivateKey::from_byte_array(
        &rand::random::<[u8; 32]>(),
        ctx.network,
    )
    .unwrap();
    let imported = SingleKeyView::from_views(&store, &index, ctx.network, Some(&ctx.app_kv()))
        .import_wif(
            &key.to_wif(),
            AliasSource::UserEntered("Healthy key".into()),
        )
        .unwrap();
    assert!(!ctx.wallet_context().has_any_wallet());

    ctx.ensure_wallet_backend(sender)
        .await
        .expect("one malformed legacy envelope must not prevent backend initialization");
    {
        let wallets = ctx.wallet_context().wallets();
        assert_eq!(wallets.len(), 1);
        assert!(wallets.contains_key(&healthy_hash));
        assert!(!wallets.contains_key(&malformed_hash));
    }
    {
        let wallets = ctx.wallet_context().single_key_wallets();
        assert_eq!(wallets.len(), 1);
        assert_eq!(
            wallets
                .values()
                .next()
                .unwrap()
                .read()
                .unwrap()
                .address
                .to_string(),
            imported.address,
        );
    }
    assert!(ctx.has_wallet.load(Ordering::Relaxed));
    ctx.wallet_backend().unwrap().shutdown().await;
}

/// F140 — a wallet migrated from legacy `data.db` must be visible right
/// after the migration completes, NOT only after a second restart. The bug:
/// `WalletBackend::new` runs `hydrate_context_wallets` against the still-
/// empty sidecars at first boot; migration then populates the sidecars but
/// never re-hydrates the wallet context's HD registry, so the in-memory map stays empty until
/// the next launch reads the now-populated sidecars. The fix re-hydrates at
/// the end of a successful migration.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn migrated_wallet_is_visible_without_second_restart() {
    let (ctx, sender, _tmp) = offline_testnet_context();

    // Seed a legacy `wallet` row with a valid xpub so the migration's
    // seed + meta passes produce a hydratable wallet.
    use crate::database::test_helpers::seed_legacy_unprotected_hd_wallet_row;
    let seed = crate::test_support::keys::seed();
    let seed_hash: WalletSeedHash = crate::model::wallet::ClosedKeyItem::compute_seed_hash(&seed);
    let epk = legacy_master_epk_bytes(&seed);
    seed_legacy_unprotected_hd_wallet_row(
        &ctx.db,
        &seed_hash,
        &seed,
        &epk,
        "migrated-wallet",
        Network::Testnet,
    )
    .expect("insert legacy wallet row");

    // Wire the backend: hydration runs now, against the EMPTY sidecars
    // (migration has not run yet), so the wallet context's HD registry is empty.
    ctx.ensure_wallet_backend(sender)
        .await
        .expect("ensure_wallet_backend should succeed offline");
    assert!(
        !ctx.wallet_context().contains_hd(&seed_hash),
        "precondition: the migrated wallet is not yet hydrated (sidecars empty at wiring)"
    );

    // Run the migration. It populates the sidecars AND now re-hydrates.
    crate::backend_task::migration::finish_unwire::run(&ctx)
        .await
        .expect("migration should succeed");

    // The migrated wallet must be visible WITHOUT a second backend build.
    assert!(
        ctx.wallet_context().contains_hd(&seed_hash),
        "the migrated wallet must be in the wallet context's HD registry right after migration (no second restart)"
    );
    assert!(
        ctx.has_wallet.load(Ordering::Relaxed),
        "has_wallet must be true after a migrated wallet is hydrated"
    );

    ctx.wallet_backend()
        .expect("backend wired")
        .shutdown()
        .await;
}

/// F140 (resolve half) — a wallet migrated from legacy `data.db` at cold
/// start must be RESOLVABLE through the wallet backend right after the
/// migration completes, NOT only after a second restart. The bug: the
/// post-migration re-hydration (`hydrate_context_wallets`) refills
/// the wallet context's HD registry (so the wallet shows in the picker and addresses resolve),
/// but it never re-runs the W2 cold-boot reconciliation
/// (`bootstrap_loaded_wallets` → `ensure_upstream_registered`). So the
/// upstream `id_map` stays empty and every seed-keyed operation
/// (`resolve_wallet`) returns `WalletNotLoaded` until the next launch —
/// exactly the "wallet still loading" banner that repeats forever in the
/// field report. The companion F140 test above only proves the wallet context's HD registry
/// visibility; this one proves upstream registration, which is what
/// `resolve_wallet` keys off.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn migrated_wallet_is_upstream_registered_without_second_restart() {
    let (ctx, sender, _tmp) = offline_testnet_context();

    // Seed a legacy unprotected `wallet` row whose verbatim seed and
    // published xpub agree, so the migration's seed + meta passes produce a
    // wallet the W2 fund-routing gate will accept.
    use crate::database::test_helpers::seed_legacy_unprotected_hd_wallet_row;
    let seed = crate::test_support::keys::seed();
    let seed_hash: WalletSeedHash = crate::model::wallet::ClosedKeyItem::compute_seed_hash(&seed);
    let epk = legacy_master_epk_bytes(&seed);
    seed_legacy_unprotected_hd_wallet_row(
        &ctx.db,
        &seed_hash,
        &seed,
        &epk,
        "migrated-wallet",
        Network::Testnet,
    )
    .expect("insert legacy wallet row");

    // Wire the backend: hydration + the cold-boot bootstrap run NOW, against
    // the EMPTY sidecars (the migration has not run yet), so the upstream
    // persistor is empty and nothing is registered.
    ctx.ensure_wallet_backend(sender)
        .await
        .expect("ensure_wallet_backend should succeed offline");
    let backend = ctx.wallet_backend().expect("backend wired");
    assert!(
        !backend.is_wallet_registered(&seed_hash),
        "precondition: the migrated wallet is not yet upstream-registered (sidecars empty at wiring)"
    );

    // Run the cold-start migration. It populates the sidecars, re-hydrates
    // the wallet context's HD registry, AND must re-run the W2 cold-boot reconciliation so the
    // just-migrated wallet is registered upstream.
    crate::backend_task::migration::finish_unwire::run(&ctx)
        .await
        .expect("migration should succeed");

    // The migrated wallet must be RESOLVABLE WITHOUT a second backend build:
    // `is_wallet_registered` reads the same `id_map` that `resolve_wallet`
    // consults, so this is a deterministic proxy for "`resolve_wallet`
    // succeeds".
    assert!(
        backend.is_wallet_registered(&seed_hash),
        "the migrated wallet must be upstream-registered right after migration (no second restart)"
    );

    backend.shutdown().await;
}

/// A migrated protected wallet keeps the interactive migration pending without
/// changing the legacy database until the user unlocks or skips it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn migrated_protected_wallet_waits_without_modifying_legacy_database() {
    use crate::database::test_helpers::seed_legacy_protected_hd_wallet_row;
    use crate::model::wallet::encryption::encrypt_message;

    let (ctx, sender, tmp) = offline_testnet_context();
    let seed = crate::test_support::keys::seed();
    let passphrase = "correct-horse-battery-staple";
    let seed_hash: WalletSeedHash = crate::model::wallet::ClosedKeyItem::compute_seed_hash(&seed);
    let epk = legacy_master_epk_bytes(&seed);
    let crate::model::wallet::encryption::EncryptedEnvelope {
        ciphertext: encrypted_seed,
        salt,
        nonce,
    } = encrypt_message(&seed, passphrase).expect("encrypt legacy seed");
    seed_legacy_protected_hd_wallet_row(
        &ctx.db,
        &seed_hash,
        &encrypted_seed,
        &salt,
        &nonce,
        &epk,
        "protected-wallet",
        Some("the usual passphrase"),
        Network::Testnet,
    )
    .expect("insert legacy protected wallet row");
    let legacy_path = tmp.path().join("data.db");
    let legacy_before = std::fs::read(&legacy_path).expect("snapshot legacy database");

    ctx.install_secret_prompt(Arc::new(
        crate::wallet_backend::secret_prompt::test_support::TestPrompt::never(),
    ));

    ctx.ensure_wallet_backend(sender)
        .await
        .expect("ensure_wallet_backend should succeed offline");
    let backend = ctx.wallet_backend().expect("backend wired");

    let migration_context = Arc::clone(&ctx);
    let migration = tokio::spawn(async move {
        crate::backend_task::migration::finish_unwire::run(&migration_context).await
    });
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        if matches!(
            ctx.migration_status().state().as_ref(),
            MigrationState::AwaitingWalletPasswords { wallets } if wallets == &vec![seed_hash]
        ) {
            break;
        }
        assert!(tokio::time::Instant::now() < deadline);
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }

    assert!(!migration.is_finished());
    assert_eq!(ctx.locked_wallet_hashes(), vec![seed_hash]);
    assert!(!backend.is_wallet_registered(&seed_hash));

    ctx.migration_status().skip_wallet(seed_hash);
    migration
        .await
        .expect("migration task must not panic")
        .expect("skipping the protected wallet must complete migration");
    let legacy_after = std::fs::read(&legacy_path).expect("re-read legacy database");
    assert_eq!(
        legacy_after, legacy_before,
        "waiting for and skipping a protected wallet must not modify the legacy database",
    );

    backend.shutdown().await;
}

/// Protected-unlock reconciliation: a password-protected wallet that hydrates
/// locked at cold boot, and therefore pauses the migration for password entry
/// (proven by
/// [`migrated_protected_wallet_waits_without_modifying_legacy_database`]), MUST
/// become upstream-registered on the unlock gesture — without a second app
/// restart.
///
/// The gap this guards: before the fix, the unlock path
/// ([`AppContext::handle_wallet_unlocked`]) only promoted the just-verified
/// seed into the session cache; it never re-drove
/// [`AppContext::bootstrap_wallet_addresses_jit`], so the wallet stayed out
/// of the upstream `id_map` that `resolve_wallet` keys off and every
/// seed-keyed operation kept failing with `WalletNotLoaded` for the rest of
/// the session. The fix re-drives the JIT bootstrap from
/// `handle_wallet_unlocked` once the seed is in the session cache; this test
/// asserts the post-unlock registration that fix enables.
///
/// A legacy protected `wallet` row hydrates `Closed` with an empty persistor,
/// then the wallet is opened with the real passphrase and
/// `handle_wallet_unlocked` is invoked exactly as the unlock popup does
/// (`src/ui/components/wallet_unlock_popup.rs`), passing the passphrase so the
/// seed resolves prompt-free from the session cache.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn protected_wallet_registers_upstream_on_unlock_without_restart() {
    use crate::database::test_helpers::seed_legacy_protected_hd_wallet_row;
    use crate::model::wallet::encryption::encrypt_message;

    let (ctx, sender, _tmp) = offline_testnet_context();

    // Stage a legacy PROTECTED `wallet` row whose published BIP44 xpub agrees
    // with the seed, so the W2 fund-routing gate accepts it once reached. The
    // passphrase is the one the test feeds back in at unlock time.
    let seed = crate::test_support::keys::seed();
    let passphrase = "correct-horse-battery-staple";
    let seed_hash: WalletSeedHash = crate::model::wallet::ClosedKeyItem::compute_seed_hash(&seed);
    let epk = legacy_master_epk_bytes(&seed);
    let crate::model::wallet::encryption::EncryptedEnvelope {
        ciphertext: encrypted_seed,
        salt,
        nonce,
    } = encrypt_message(&seed, passphrase).expect("encrypt legacy seed");
    seed_legacy_protected_hd_wallet_row(
        &ctx.db,
        &seed_hash,
        &encrypted_seed,
        &salt,
        &nonce,
        &epk,
        "protected-wallet",
        Some("the usual passphrase"),
        Network::Testnet,
    )
    .expect("insert legacy protected wallet row");

    ctx.install_secret_prompt(Arc::new(
        crate::wallet_backend::secret_prompt::test_support::TestPrompt::never(),
    ));

    // Wire the backend, then run the cold-start migration. This reproduces
    // the boot state of the acceptance flow: the protected wallet hydrates
    // into the wallet context's HD registry but stays LOCKED, and the W2 bridge defers it.
    ctx.ensure_wallet_backend(sender)
        .await
        .expect("ensure_wallet_backend should succeed offline");
    let backend = ctx.wallet_backend().expect("backend wired");
    let migration_context = Arc::clone(&ctx);
    let migration = tokio::spawn(async move {
        crate::backend_task::migration::finish_unwire::run(&migration_context).await
    });

    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    while !matches!(
        ctx.migration_status().state().as_ref(),
        MigrationState::AwaitingWalletPasswords { wallets } if wallets == &vec![seed_hash]
    ) {
        assert!(tokio::time::Instant::now() < deadline);
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }

    let wallet_arc = ctx.wallet_context().hd_wallet(&seed_hash).expect(
        "protected wallet must be hydrated into the wallet context's HD registry after migration",
    );

    // Precondition: the locked protected wallet is NOT yet registered — the
    // exact `WalletNotLoaded`-producing state the unlock must clear.
    assert!(
        !wallet_arc.read_recover().is_open(),
        "precondition: the protected wallet hydrates locked"
    );
    assert!(
        !backend.is_wallet_registered(&seed_hash),
        "precondition: a still-locked protected wallet is not upstream-registered"
    );

    // The unlock gesture, exactly as the unlock popup performs it: open the
    // in-memory wallet by verifying the passphrase, then notify the context
    // with that passphrase so the seed is promoted to the session cache and
    // (with the fix) the JIT bootstrap is re-driven.
    wallet_arc
        .write()
        .unwrap()
        .wallet_seed
        .open(passphrase)
        .expect("correct passphrase opens the wallet");
    ctx.handle_wallet_unlocked(
        &wallet_arc,
        passphrase,
        crate::context::WalletUnlockRetention::UntilAppClose,
    )
    .expect("the unlocked seed must land in the current vault");
    ctx.migration_status().notify_wallet_password_submitted();

    migration
        .await
        .expect("migration task must not panic")
        .expect("migration must complete after password submission");

    // `handle_wallet_unlocked` spawns the registration on a tracked subtask,
    // so poll the `id_map` (what `resolve_wallet` consults) with a bounded
    // deadline rather than racing it. The deadline is generous because the
    // unlock reconciliation uses the genesis-floored `Imported` birth height
    // (`ensure_upstream_registered`), and the upstream
    // `create_wallet_from_seed_bytes` scan-window setup over the empty
    // offline persistor takes several seconds with no chain to read.
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(30);
    while !backend.is_wallet_registered(&seed_hash) {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the protected wallet must be upstream-registered after unlock (no second restart)"
        );
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }

    // The wallet is now watched exactly once — the unlock reconciliation does
    // not double-watch.
    assert_eq!(
        backend.wallet_count().await,
        1,
        "exactly one wallet must be watched after the unlock reconciliation"
    );
    assert_eq!(
        backend.registration_attempt_count(),
        1,
        "the migration and unlock paths must join one registration flight",
    );

    // Tier-2 keep-protection migration post-conditions. The
    // unlock decrypted the legacy AES-GCM envelope and RE-WRAPPED the seed
    // as a Tier-2 object-password envelope (protection KEPT, not downgraded
    // to a raw secret), then removes the redundant legacy envelope.
    let store = ctx.secret_store();
    let seed_view = WalletSeedView::new(&store);
    // Steady state is Tier-2 protected.
    assert_eq!(
        seed_view.scheme(&seed_hash).expect("scheme"),
        crate::wallet_backend::secret_seam::SecretScheme::Protected,
        "the seed must be re-wrapped to Tier-2, never downgraded to raw"
    );
    // A raw (password-free) read of a protected seed must fail — never strip.
    assert!(
        seed_view.get_raw(&seed_hash).is_err(),
        "a raw read of a Tier-2-protected seed must fail"
    );
    // It reads back only WITH the object password, byte-for-byte.
    let pw = platform_wallet_storage::secrets::SecretString::new(passphrase);
    let protected = seed_view
        .get_protected(&seed_hash, &pw)
        .expect("protected read")
        .expect("the seed must be re-stored as Tier-2 after the migrating unlock");
    assert_eq!(
        &*protected, &seed,
        "Tier-2 seed must equal the true 64-byte seed"
    );
    assert!(
        seed_view
            .legacy_envelope_get(&seed_hash)
            .expect("legacy read")
            .is_none(),
        "the protected seed must have exactly one vault copy after the storage update"
    );
    // The sidecar password flag STAYS true — protection was kept, so the
    // metadata stays accurate (no downgrade flip).
    let meta = WalletMetaView::new(&ctx.app_kv())
        .get(Network::Testnet, &seed_hash)
        .expect("wallet meta present");
    assert!(
        meta.uses_password,
        "WalletMeta.uses_password must stay true — Tier-2 keeps protection"
    );

    // A SECOND secret resolve still requires the object password (Tier-2 is
    // not prompt-free): a scripted prompt that supplies it resolves the seed.
    use crate::wallet_backend::secret_prompt::test_support::{ScriptedAnswer, TestPrompt};
    use crate::wallet_backend::{SecretAccess, SecretScope};
    let prompt = std::sync::Arc::new(TestPrompt::new([ScriptedAnswer::once(passphrase)]));
    let sa = SecretAccess::new(ctx.secret_store(), prompt.clone(), Network::Testnet);
    let resolved = sa
        .with_secret(&SecretScope::HdSeed { seed_hash }, |pt| {
            Ok(pt.expose_hd_seed().copied())
        })
        .await
        .expect("second resolve with the password");
    assert_eq!(resolved, Some(seed), "password resolve returns the seed");
    assert_eq!(
        prompt.ask_count(),
        1,
        "the protected seed prompts exactly once"
    );

    backend.shutdown().await;
}

/// F61 — clearing the SPV chain cache removes every `dash-spv` storage
/// folder/file (and the storage lock) under the per-network directory while
/// leaving the wallet database (`det-<network>.sqlite`, a data-dir sibling)
/// and the legacy shielded sidecar intact. The pre-fix `clear_spv_data` was a
/// no-op that still reported success.
#[test]
fn clear_spv_chain_storage_removes_chain_cache_but_keeps_wallet_sidecars() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let spv_dir = spv_storage_dir(tmp.path(), Network::Testnet);
    std::fs::create_dir_all(&spv_dir).expect("create spv dir");

    // Plant one file inside each chain-storage folder, plus the loose
    // peers.dat and the sibling storage lock.
    for entry in [
        "block_headers",
        "filter_headers",
        "filters",
        "blocks",
        "metadata",
        "masternodestate",
    ] {
        let folder = spv_dir.join(entry);
        std::fs::create_dir_all(&folder).expect("create chain folder");
        std::fs::write(folder.join("segment.dat"), b"x").expect("write chain segment");
    }
    std::fs::write(spv_dir.join("peers.dat"), b"peers").expect("write peers");
    std::fs::write(spv_dir.with_extension("lock"), b"lock").expect("write lock");

    // Plant the wallet database and the legacy shielded sidecar that must
    // survive the clear.
    let wallet_sqlite = wallet_database_path(tmp.path(), Network::Testnet);
    let shielded_tree = spv_dir.join("shielded-commitment-tree.sqlite");
    std::fs::write(&wallet_sqlite, b"wallet").expect("write wallet sqlite");
    std::fs::write(&shielded_tree, b"tree").expect("write shielded tree");

    clear_spv_chain_storage(tmp.path(), Network::Testnet).expect("clear must succeed");

    for entry in SPV_CHAIN_STORAGE_ENTRIES {
        assert!(
            !spv_dir.join(entry).exists(),
            "chain-storage entry {entry} must be deleted"
        );
    }
    assert!(
        !spv_dir.with_extension("lock").exists(),
        "the storage lock must be deleted"
    );
    assert!(
        wallet_sqlite.exists(),
        "the wallet database must survive an SPV-cache clear"
    );
    assert!(
        shielded_tree.exists(),
        "the shielded commitment tree must survive an SPV-cache clear"
    );
}

/// F61 — a never-synced network has no SPV directory at all; clearing it is
/// a success, not an error.
#[test]
fn clear_spv_chain_storage_is_ok_when_directory_absent() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let spv_dir = spv_storage_dir(tmp.path(), Network::Testnet);
    assert!(
        !spv_dir.exists(),
        "precondition: no spv dir on a fresh install"
    );
    clear_spv_chain_storage(tmp.path(), Network::Testnet)
        .expect("clearing an absent cache must succeed");
}

/// Chain storage moved to another disk and symlinked back is cleared by
/// unlinking the links; the data they point at is never followed or touched.
#[cfg(unix)]
#[test]
fn clear_spv_chain_storage_unlinks_symlinked_entries() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let other_disk = tempfile::tempdir().expect("tempdir");
    std::fs::write(other_disk.path().join("segment.dat"), b"elsewhere").unwrap();
    let spv_dir = spv_storage_dir(tmp.path(), Network::Testnet);
    std::fs::create_dir_all(&spv_dir).unwrap();
    std::os::unix::fs::symlink(other_disk.path(), spv_dir.join("block_headers")).unwrap();
    std::os::unix::fs::symlink(
        other_disk.path().join("segment.dat"),
        spv_dir.join("peers.dat"),
    )
    .unwrap();

    clear_spv_chain_storage(tmp.path(), Network::Testnet)
        .expect("symlinked chain storage must not block the clear");

    for entry in ["block_headers", "peers.dat"] {
        assert!(spv_dir.join(entry).symlink_metadata().is_err(), "{entry}");
    }
    assert!(other_disk.path().join("segment.dat").exists());
}

/// Seed a legacy password-protected `single_key_wallet` row into the
/// context's `data.db`, encrypted under `password`. Returns the
/// derived address. The default test DB created `single_key_wallet`
/// via `create_tables(true)`, so we only INSERT.
fn seed_legacy_protected_single_key(
    ctx: &Arc<AppContext>,
    raw_key: &[u8; 32],
    password: &str,
    alias: Option<&str>,
) -> String {
    use crate::model::wallet::single_key::ClosedSingleKey;
    use dash_sdk::dpp::dashcore::{Address, PrivateKey};

    let path = ctx.db.db_file_path().expect("data.db path");
    let conn = rusqlite::Connection::open(&path).expect("open data.db");

    let crate::model::wallet::encryption::EncryptedEnvelope {
        ciphertext,
        salt,
        nonce,
    } = ClosedSingleKey::encrypt_private_key(raw_key, password).expect("encrypt");
    let priv_key = PrivateKey::from_byte_array(raw_key, Network::Testnet).expect("priv");
    let pub_key = priv_key.public_key();
    let address = Address::p2pkh(&pub_key, Network::Testnet).to_string();
    let key_hash = ClosedSingleKey::compute_key_hash(raw_key);
    conn.execute(
        "INSERT INTO single_key_wallet
            (key_hash, encrypted_private_key, salt, nonce, public_key,
             address, alias, uses_password, network)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 1, ?8)",
        rusqlite::params![
            key_hash.as_slice(),
            ciphertext,
            salt,
            nonce,
            pub_key.inner.to_compressed().to_vec(),
            address,
            alias,
            Network::Testnet.to_string(),
        ],
    )
    .expect("insert legacy protected row");
    address
}

/// T-SK-03 end-to-end — a legacy password-protected single-key row is
/// restored with the correct old password: the key lands in the modern
/// vault, becomes listable, and drops off the pending list. A wrong
/// password leaves the legacy row intact and surfaces the generic
/// failure (no oracle, no corruption).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restore_protected_single_key_round_trip_and_wrong_password() {
    use crate::backend_task::migration::single_key_restore::{
        list_pending_protected_restores, restore_protected_single_key,
    };
    use crate::wallet_backend::single_key::ImportPassphrase;

    let (ctx, sender, _tmp) = offline_testnet_context();
    ctx.ensure_wallet_backend(sender)
        .await
        .expect("ensure_wallet_backend should succeed offline");

    let raw = crate::test_support::keys::secret_bytes();
    let address =
        seed_legacy_protected_single_key(&ctx, &raw, "old-legacy-password", Some("savings"));

    // The protected row shows up as pending (still encrypted under the
    // old password; not in the modern vault yet).
    let pending = list_pending_protected_restores(&ctx).expect("list pending");
    assert_eq!(
        pending.pending.len(),
        1,
        "exactly one protected row awaits restore"
    );
    assert_eq!(pending.pending[0].address, address);
    assert_eq!(pending.unreadable, 0);

    // Wrong password: generic failure, nothing restored, row intact.
    let err = restore_protected_single_key(
        &ctx,
        &address,
        "WRONG-password",
        ImportPassphrase::default(),
    )
    .expect_err("wrong password must fail");
    assert!(
        matches!(err, TaskError::SingleKeyPassphraseIncorrect),
        "wrong password must surface the generic incorrect error, got {err:?}"
    );
    let still_pending = list_pending_protected_restores(&ctx).expect("re-list pending");
    assert_eq!(
        still_pending.pending.len(),
        1,
        "a failed restore must leave the protected row pending and uncorrupted"
    );

    // Correct password: the key is restored into the modern vault under
    // a fresh passphrase and becomes listable at the same address (S5).
    let restored_addr = restore_protected_single_key(
        &ctx,
        &address,
        "old-legacy-password",
        ImportPassphrase {
            passphrase: Some(zeroize::Zeroizing::new("a-fresh-strong-passphrase".into())),
            hint: Some("the new one".into()),
        },
    )
    .expect("correct password must restore the key");
    assert_eq!(restored_addr, address, "restored address must be stable");

    // It is now in the modern single-key index and no longer pending.
    let backend = ctx.wallet_backend().expect("backend wired");
    let listed = backend.single_key().list();
    assert!(
        listed
            .iter()
            .any(|k| k.address == address && k.has_passphrase),
        "restored key must be listable and passphrase-protected"
    );
    let after = list_pending_protected_restores(&ctx).expect("final pending");
    assert!(
        after.pending.is_empty(),
        "the restored key must drop off the pending list"
    );
}

/// Restoring a protected key copies it into the current vault without changing
/// the legacy SQLite recovery file, even when no new passphrase is selected.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restore_without_new_passphrase_leaves_legacy_database_unchanged() {
    use crate::backend_task::migration::single_key_restore::restore_protected_single_key;
    use crate::wallet_backend::single_key::ImportPassphrase;

    let (ctx, sender, _tmp) = offline_testnet_context();
    ctx.ensure_wallet_backend(sender)
        .await
        .expect("ensure_wallet_backend should succeed offline");

    let raw = crate::test_support::keys::secret_bytes();
    let address =
        seed_legacy_protected_single_key(&ctx, &raw, "old-legacy-password", Some("plain"));
    let legacy_path = ctx.db.db_file_path().expect("file-backed test database");
    let before = std::fs::read(&legacy_path).expect("snapshot legacy database");

    // Restore WITHOUT a new passphrase → has_passphrase == false.
    restore_protected_single_key(
        &ctx,
        &address,
        "old-legacy-password",
        ImportPassphrase::default(),
    )
    .expect("restore without a new passphrase must succeed");
    let backend = ctx.wallet_backend().expect("backend wired");
    assert!(
        backend
            .single_key()
            .list()
            .iter()
            .any(|k| k.address == address && !k.has_passphrase),
        "the key must be restored unprotected (has_passphrase == false)"
    );

    assert_eq!(
        std::fs::read(&legacy_path).expect("read legacy database after restore"),
        before,
        "restoring must not update or drop anything in the legacy database",
    );
}

/// Build a deterministic compressed testnet WIF from `raw` so the
/// single-key import tests stay offline and reproducible.
fn testnet_wif_from_raw(raw: &[u8; 32]) -> String {
    use dash_sdk::dpp::dashcore::PrivateKey;
    PrivateKey::from_byte_array(raw, Network::Testnet)
        .expect("valid private key bytes")
        .to_wif()
}

/// Importing a **passphrase-protected** single key must NOT retain the
/// decrypted private key in the long-lived `single_key_wallets` session
/// map. The in-memory mirror must come back closed — exactly the shape
/// cold boot reconstructs — so the per-key passphrase is not silently
/// defeated by a plaintext copy lingering for the whole session.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn protected_single_key_import_does_not_retain_plaintext_in_session_map() {
    use crate::wallet_backend::single_key::ImportPassphrase;

    let (ctx, sender, _tmp) = offline_testnet_context();
    ctx.ensure_wallet_backend(sender)
        .await
        .expect("ensure_wallet_backend should succeed offline");

    let raw = crate::test_support::keys::secret_bytes();
    let wif = testnet_wif_from_raw(&raw);

    let passphrase = ImportPassphrase {
        passphrase: Some(zeroize::Zeroizing::new("a-strong-passphrase".into())),
        hint: Some("the test one".into()),
    };
    let (imported, wallet_arc) = ctx
        .import_single_key_wif(
            &wif,
            crate::model::wallet::alias::AliasSource::Preserved(Some("protected".into())),
            passphrase,
        )
        .expect("protected import must succeed");
    assert!(
        imported.has_passphrase,
        "the imported metadata must record the per-key passphrase"
    );

    // The in-memory mirror must be closed: no `is_open`, no plaintext key
    // obtainable, and the underlying data must be the encrypted variant.
    let guard = wallet_arc.read().expect("read mirror");
    assert!(
        !guard.is_open(),
        "a protected single key must be mirrored closed, not open with plaintext"
    );
    assert!(
        guard.private_key(Network::Testnet).is_none(),
        "no plaintext private key may be retrievable from the session-map mirror"
    );
    assert!(
        matches!(
            guard.private_key_data,
            crate::model::wallet::single_key::SingleKeyData::Closed(_)
        ),
        "the mirrored key data must be the Closed (encrypted) variant"
    );
    assert!(
        guard.uses_password,
        "the mirror must advertise that it needs a password"
    );

    // The same closed entry must be the one tracked in the session map.
    let key_hash = guard.key_hash();
    drop(guard);
    let map = ctx.wallet_context().single_key_wallets();
    let in_map = map.get(&key_hash).expect("imported key present in map");
    assert!(
        !in_map.read().expect("read map entry").is_open(),
        "the session-map entry for a protected key must stay closed"
    );
}

/// Re-importing a key with protection changes its runtime key hash; removing
/// the key afterwards must not leave the first import's handle selectable.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn protection_changing_reimport_then_forget_leaves_no_stale_handle() {
    use crate::wallet_backend::single_key::ImportPassphrase;

    let (ctx, sender, _tmp) = offline_testnet_context();
    ctx.ensure_wallet_backend(sender)
        .await
        .expect("ensure_wallet_backend should succeed offline");

    let raw = crate::test_support::keys::secret_bytes();
    let wif = testnet_wif_from_raw(&raw);
    let import = |passphrase| {
        ctx.import_single_key_wif(
            &wif,
            crate::model::wallet::alias::AliasSource::Preserved(None),
            passphrase,
        )
        .expect("import must succeed")
    };
    let (imported, _) = import(ImportPassphrase::default());
    import(ImportPassphrase {
        passphrase: Some(zeroize::Zeroizing::new("a-strong-passphrase".into())),
        hint: None,
    });
    assert_eq!(ctx.wallet_context().single_key_wallets().len(), 1);

    ctx.wallet_backend()
        .unwrap()
        .single_key()
        .forget(&imported.address)
        .expect("forget must succeed");
    assert!(!ctx.wallet_context().has_single_key_wallets());
}

/// Removing the last HD wallet keeps `has_wallet` set while an imported key
/// is still loaded, matching hydration and import.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn remove_last_hd_wallet_keeps_has_wallet_with_imported_key() {
    use crate::wallet_backend::single_key::ImportPassphrase;

    let (ctx, sender, _tmp) = offline_testnet_context();
    ctx.ensure_wallet_backend(sender)
        .await
        .expect("ensure_wallet_backend should succeed offline");

    let seed = crate::test_support::keys::seed();
    let wallet = crate::model::wallet::Wallet::new_from_seed(seed, Network::Testnet, None, None)
        .expect("build wallet");
    let (seed_hash, _) = ctx
        .register_wallet(wallet, &seed, WalletOrigin::Fresh)
        .expect("register wallet");
    let raw = crate::test_support::keys::secret_bytes();
    ctx.import_single_key_wif(
        &testnet_wif_from_raw(&raw),
        crate::model::wallet::alias::AliasSource::Preserved(None),
        ImportPassphrase::default(),
    )
    .expect("import must succeed");

    ctx.remove_wallet(&seed_hash).expect("remove wallet");
    assert!(
        ctx.has_wallet.load(Ordering::Relaxed),
        "an imported key is still loaded after the last HD wallet is removed"
    );
}

/// Companion to the protected-key test: an **unprotected** single key
/// has no passphrase by definition, so plaintext in the session map is
/// inherent and the mirror is expected to be open. This guards against
/// over-correcting and breaking the no-passphrase fast path.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unprotected_single_key_import_mirrors_open() {
    use crate::wallet_backend::single_key::ImportPassphrase;

    let (ctx, sender, _tmp) = offline_testnet_context();
    ctx.ensure_wallet_backend(sender)
        .await
        .expect("ensure_wallet_backend should succeed offline");

    let raw = crate::test_support::keys::secret_bytes();
    let wif = testnet_wif_from_raw(&raw);

    let (imported, wallet_arc) = ctx
        .import_single_key_wif(
            &wif,
            crate::model::wallet::alias::AliasSource::Preserved(Some("plain".into())),
            ImportPassphrase::default(),
        )
        .expect("unprotected import must succeed");
    assert!(
        !imported.has_passphrase,
        "an unprotected import must record no per-key passphrase"
    );

    let guard = wallet_arc.read().expect("read mirror");
    assert!(
        guard.is_open(),
        "an unprotected single key is mirrored open (plaintext is inherent)"
    );
    assert!(
        guard.private_key(Network::Testnet).is_some(),
        "an unprotected mirror exposes its private key for signing"
    );
    assert!(
        !guard.uses_password,
        "an unprotected mirror must not advertise a password requirement"
    );
}

/// The "Unlock" gesture for a protected single key must confirm the
/// passphrase against the vault WITHOUT re-parking the decrypted private
/// key in the long-lived `single_key_wallets` map. The map entry must stay
/// closed both before and after a successful unlock; a wrong passphrase
/// surfaces the generic incorrect error.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn protected_single_key_unlock_verifies_without_reparking_plaintext() {
    use crate::wallet_backend::single_key::ImportPassphrase;

    let (ctx, sender, _tmp) = offline_testnet_context();
    ctx.ensure_wallet_backend(sender)
        .await
        .expect("ensure_wallet_backend should succeed offline");

    let raw = crate::test_support::keys::secret_bytes();
    let wif = testnet_wif_from_raw(&raw);
    let pass = "a-strong-passphrase";

    let passphrase = ImportPassphrase {
        passphrase: Some(zeroize::Zeroizing::new(pass.into())),
        hint: None,
    };
    let (_imported, wallet_arc) = ctx
        .import_single_key_wif(
            &wif,
            crate::model::wallet::alias::AliasSource::Preserved(Some("protected".into())),
            passphrase,
        )
        .expect("protected import must succeed");
    let address = wallet_arc.read().expect("read mirror").address.to_string();

    // Closed before the unlock gesture.
    assert!(
        !wallet_arc.read().expect("read mirror").is_open(),
        "a protected key must be closed before unlock"
    );

    // A wrong passphrase surfaces the generic incorrect error and leaves
    // the entry closed.
    let wrong = ctx
        .verify_single_key_passphrase(&address, "not-the-passphrase")
        .expect_err("a wrong passphrase must fail");
    assert!(
        matches!(wrong, TaskError::SingleKeyPassphraseIncorrect),
        "wrong passphrase must surface the generic incorrect error, got {wrong:?}"
    );
    assert!(
        !wallet_arc.read().expect("read mirror").is_open(),
        "a failed unlock must leave the key closed"
    );

    // The correct passphrase verifies successfully — and the key STILL
    // stays closed: no plaintext is re-parked in the session map.
    ctx.verify_single_key_passphrase(&address, pass)
        .expect("the correct passphrase must verify");
    let guard = wallet_arc.read().expect("read mirror");
    assert!(
        !guard.is_open(),
        "a successful unlock must NOT open the map entry (no plaintext re-parked)"
    );
    assert!(
        guard.private_key(Network::Testnet).is_none(),
        "no plaintext private key may be retrievable after unlock"
    );
    assert!(
        matches!(
            guard.private_key_data,
            crate::model::wallet::single_key::SingleKeyData::Closed(_)
        ),
        "the map entry must remain the Closed (encrypted) variant after unlock"
    );
}

// ──────────────────────────────────────────────────────────────────────
// Automatic identity-discovery trigger / latch / re-arm
// ──────────────────────────────────────────────────────────────────────

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn all_wallets_discovery_latch_is_one_shot_until_stop_spv() {
    let (ctx, sender, _tmp) = offline_testnet_context();
    ctx.ensure_wallet_backend(sender)
        .await
        .expect("ensure_wallet_backend should succeed offline");

    assert!(
        !ctx.identity_autodiscovery_fired.load(Ordering::SeqCst),
        "latch starts unfired"
    );

    // First fire latches; a second fire is swallowed (no second sweep).
    ctx.queue_all_wallets_identity_discovery();
    assert!(
        ctx.identity_autodiscovery_fired.load(Ordering::SeqCst),
        "first call must set the one-shot latch"
    );
    ctx.queue_all_wallets_identity_discovery();
    assert!(
        ctx.identity_autodiscovery_fired.load(Ordering::SeqCst),
        "latch stays set; the second call is a no-op"
    );

    // stop_spv re-arms the latch so the next reconnect runs discovery again.
    ctx.stop_spv().await;
    assert!(
        !ctx.identity_autodiscovery_fired.load(Ordering::SeqCst),
        "stop_spv must clear the latch to re-arm discovery on reconnect"
    );
}

/// Register a wallet the way the import screen does, on a context whose SDK
/// is a mock so no identity lookup leaves the process.
async fn context_with_imported_wallet(
    seed: [u8; 64],
) -> (
    Arc<AppContext>,
    tempfile::TempDir,
    WalletSeedHash,
    Arc<RwLock<Wallet>>,
) {
    let (ctx, sender, tmp) = offline_testnet_context();
    ctx.ensure_wallet_backend(sender)
        .await
        .expect("ensure_wallet_backend should succeed offline");
    ctx.sdk.store(Arc::new(dash_sdk::Sdk::new_mock()));

    let wallet = Wallet::new_from_seed(seed, Network::Testnet, None, None).expect("build wallet");
    let (seed_hash, wallet) = ctx
        .register_wallet(wallet, &seed, WalletOrigin::Imported)
        .expect("register imported wallet");
    (ctx, tmp, seed_hash, wallet)
}

/// Whether a discovery pass has started looking this wallet's identities up.
/// Every lookup first derives its key into the wallet's auth-key cache, and
/// registering a wallet with no known identities leaves that cache empty.
fn identity_lookups_started(ctx: &Arc<AppContext>, seed_hash: &WalletSeedHash) -> bool {
    !ctx.wallet_backend()
        .expect("backend wired")
        .auth_pubkey_cache()
        .get(Network::Testnet, seed_hash)
        .is_empty()
}

async fn wait_for_identity_lookups(ctx: &Arc<AppContext>, seed_hash: &WalletSeedHash) {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(30);
    while !identity_lookups_started(ctx, seed_hash) {
        assert!(
            tokio::time::Instant::now() < deadline,
            "identity discovery for the imported wallet never started"
        );
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn import_discovery_waits_for_the_masternode_list() {
    let (ctx, _tmp, seed_hash, wallet) =
        context_with_imported_wallet(crate::test_support::keys::seed()).await;
    assert!(
        !ctx.connection_status().masternodes_ready(),
        "precondition: the masternode list is not synced yet"
    );

    ctx.queue_wallet_identity_discovery(&wallet, 4);

    // Far longer than a pass needs to derive its first lookup key.
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    assert!(
        !identity_lookups_started(&ctx, &seed_hash),
        "import-time identity lookups must not start before the masternode list is synced"
    );

    ctx.wallet_backend()
        .expect("backend wired")
        .mark_quorum_keys_ready_for_test();
    wait_for_identity_lookups(&ctx, &seed_hash).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn import_discovery_starts_at_once_when_the_masternode_list_is_synced() {
    let (ctx, _tmp, seed_hash, wallet) =
        context_with_imported_wallet(crate::test_support::keys::seed()).await;
    ctx.wallet_backend()
        .expect("backend wired")
        .mark_quorum_keys_ready_for_test();

    ctx.queue_wallet_identity_discovery(&wallet, 4);

    wait_for_identity_lookups(&ctx, &seed_hash).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn import_discovery_shared_readiness_does_not_release_wait_or_prevent_shutdown() {
    let (ctx, sender, _tmp) = offline_testnet_context();
    ctx.ensure_wallet_backend(sender)
        .await
        .expect("wire backend");
    ctx.connection_status().set_masternodes_ready(true);
    assert!(
        !ctx.wallet_backend()
            .expect("backend wired")
            .quorum_keys_ready()
    );

    let wait = ctx.wait_for_masternodes_ready();
    tokio::pin!(wait);
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(100), &mut wait)
            .await
            .is_err(),
        "another network's readiness must not release the importing network's wait"
    );

    ctx.subtasks.cancellation_token.cancel();
    assert!(
        !tokio::time::timeout(std::time::Duration::from_secs(1), wait)
            .await
            .expect("shutdown must cancel the pending wait"),
        "shutdown must not report this network as ready"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn import_discovery_keeps_custom_depth_until_its_own_network_is_ready() {
    use crate::model::identity_discovery::IDENTITY_GAP_LIMIT;

    let (ctx, _tmp, seed_hash, wallet) =
        context_with_imported_wallet(crate::test_support::keys::seed()).await;
    let backend = ctx.wallet_backend().expect("backend wired");
    let max_identity_index = IDENTITY_GAP_LIMIT + 3;
    ctx.connection_status().set_masternodes_ready(true);
    assert!(!backend.quorum_keys_ready());

    // The import screen queues this exact request with its chosen search depth.
    ctx.queue_wallet_identity_discovery(&wallet, max_identity_index);
    tokio::time::sleep(std::time::Duration::from_millis(1200)).await;
    assert!(
        !identity_lookups_started(&ctx, &seed_hash),
        "another network's readiness must not spend the queued import scan"
    );
    assert!(ctx.subtasks.is_active("wallet_identity_discovery"));

    // The importing network can become ready even when the shared UI flag is false.
    ctx.connection_status().set_masternodes_ready(false);
    backend.mark_quorum_keys_ready_for_test();
    tokio::time::timeout(std::time::Duration::from_secs(30), async {
        while ctx.subtasks.is_active("wallet_identity_discovery") {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("the queued import scan must finish after its own network becomes ready");
    let cache = backend
        .auth_pubkey_cache()
        .get(Network::Testnet, &seed_hash);
    assert!(
        cache.get(Network::Testnet, max_identity_index, 0).is_some(),
        "the scan must retain the requested index beyond the default search window"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn import_discovery_wait_ends_at_shutdown() {
    let (ctx, _sender, _tmp) = offline_testnet_context();
    ctx.subtasks.cancellation_token.cancel();

    let ready = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        ctx.wait_for_masternodes_ready(),
    )
    .await
    .expect("a discovery waiting for the masternode list must not outlive shutdown");
    assert!(
        !ready,
        "a wait ended by shutdown must not report the masternode list as synced"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn open_wallets_snapshot_excludes_locked_wallets() {
    use crate::database::test_helpers::seed_legacy_protected_hd_wallet_row;
    use crate::model::wallet::encryption::encrypt_message;

    let (ctx, sender, _tmp) = offline_testnet_context();

    // A locked, password-protected wallet staged via the legacy migration
    // row: it hydrates `WalletSeed::Closed` and must be excluded.
    let locked_seed = crate::test_support::keys::seed();
    let locked_hash: WalletSeedHash =
        crate::model::wallet::ClosedKeyItem::compute_seed_hash(&locked_seed);
    let epk = legacy_master_epk_bytes(&locked_seed);
    let crate::model::wallet::encryption::EncryptedEnvelope {
        ciphertext: encrypted_seed,
        salt,
        nonce,
    } = encrypt_message(&locked_seed, "a-passphrase-never-fed-back").expect("encrypt seed");
    seed_legacy_protected_hd_wallet_row(
        &ctx.db,
        &locked_hash,
        &encrypted_seed,
        &salt,
        &nonce,
        &epk,
        "locked-wallet",
        None,
        Network::Testnet,
    )
    .expect("insert legacy protected wallet row");

    ctx.ensure_wallet_backend(sender)
        .await
        .expect("ensure_wallet_backend should succeed offline");
    let backend = ctx.wallet_backend().expect("backend wired");

    // An open, no-password wallet registered alongside it.
    let open_seed = crate::test_support::keys::seed();
    let open_wallet =
        crate::model::wallet::Wallet::new_from_seed(open_seed, Network::Testnet, None, None)
            .expect("build open wallet");
    let open_hash = open_wallet.seed_hash();
    ctx.register_wallet(open_wallet, &open_seed, WalletOrigin::Fresh)
        .expect("register open wallet");

    let snapshot: Vec<WalletSeedHash> = ctx
        .open_wallets()
        .iter()
        .map(|w| w.read_recover().seed_hash())
        .collect();

    assert!(
        snapshot.contains(&open_hash),
        "the open wallet must be in the snapshot"
    );
    assert!(
        !snapshot.contains(&locked_hash),
        "the locked protected wallet must be excluded from the snapshot"
    );

    backend.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rediscovery_update_preserves_user_alias_and_wallet_binding() {
    use crate::model::qualified_identity::encrypted_key_storage::KeyStorage;
    use crate::model::qualified_identity::{IdentityStatus, IdentityType, QualifiedIdentity};
    use dash_sdk::dpp::identity::Identity;
    use dash_sdk::platform::Identifier;
    use std::collections::BTreeMap;

    let (ctx, sender, _tmp) = offline_testnet_context();
    ctx.ensure_wallet_backend(sender)
        .await
        .expect("ensure_wallet_backend should succeed offline");
    let backend = ctx.wallet_backend().expect("backend wired");

    let identity_id = Identifier::from([7u8; 32]);
    let make_qi = |alias: Option<&str>| {
        let identity = Identity::create_basic_identity(identity_id, ctx.platform_version())
            .expect("basic identity");
        QualifiedIdentity {
            identity,
            associated_voter_identity: None,
            associated_operator_identity: None,
            associated_owner_key_id: None,
            identity_type: IdentityType::User,
            alias: alias.map(str::to_string),
            private_keys: KeyStorage::default(),
            dpns_names: vec![],
            associated_wallets: BTreeMap::new(),
            secret_access: None,
            wallet_index: None,
            top_ups: BTreeMap::new(),
            status: IdentityStatus::Active,
            network: Network::Testnet,
        }
    };

    // Initial store with a user alias and a wallet binding.
    let wallet_hash: WalletSeedHash = [0x09u8; 32];
    ctx.insert_local_qualified_identity(&make_qi(Some("my-id")), &Some((wallet_hash, 3)))
        .expect("insert identity with alias");

    // Simulate re-discovery: build a FRESH QI with no alias, carry the
    // existing alias (the carry-over under test), then update in place.
    let mut refreshed = make_qi(None);
    let existing = ctx
        .get_identity_by_id(&identity_id)
        .expect("load existing")
        .expect("identity present");
    refreshed.alias = existing.alias;
    ctx.update_local_qualified_identity(&refreshed)
        .expect("update preserving alias");

    // The alias survives, and the wallet binding is preserved by the update.
    let reloaded = ctx
        .get_identity_by_id(&identity_id)
        .expect("reload identity")
        .expect("identity present after update");
    assert_eq!(
        reloaded.alias.as_deref(),
        Some("my-id"),
        "the user alias must survive a re-discovery update (F-1 regression guard)"
    );
    assert_eq!(
        reloaded.wallet_index,
        Some(3),
        "the wallet binding index must be preserved across the update"
    );

    backend.shutdown().await;
}

/// C.7 regression guard: `ensure_identity_funding_accounts` must succeed on
/// a cold-booted (watch-only) wallet for a fresh `IdentityTopUp{index}`.
///
/// # Background
///
/// DET always reloads wallets **seedless** from the upstream persister.
/// `WalletBackend::new` → `load_from_persistor_seedless` → upstream
/// `load_from_persistor()` → `Wallet::new_external_signable(…)`.  The wallet has
/// the BIP44/BIP32 accounts it was persisted with, but **no root private
/// key**.
///
/// `WalletAccountCreationOptions::Default` (used by
/// `register_wallet_from_seed`) creates `IdentityRegistration` by default
/// and persists it in the account manifest.  `IdentityTopUp{n}` is NOT
/// created by default — it is added only after a register/top-up, so on
/// every cold boot the manifest lacks it.
///
/// Before the fix, `provision_identity_funding_account` called
/// `kw.add_account(account_type, None)`.  On a cold-boot wallet that path
/// reaches `root_extended_keys.rs:428` and fails:
///
///   `WalletBackend { source: AssetLockTransaction("Invalid parameter:
///    Watch-only wallet has no private key") }`
///
/// After the fix it builds a short-lived signable wallet from the provided
/// seed bytes, derives the account xpub, and calls
/// `kw.add_account(account_type, Some(xpub))` — succeeds regardless of
/// private-key availability.
///
/// # Why deterministic
///
/// The cold-booted wallet unconditionally has no root private key; the
/// failure path is hit every time regardless of timing or network state.
///
/// # Test structure
///
/// Two-boot scenario to match production:
///   1. **Boot 1**: wire backend, write both sidecars (wallet-meta + upstream
///      persister) from seed.
///   2. **Boot 2 (cold)**: `WalletBackend::new` over a copy of the same
///      data dir runs `load_from_persistor_seedless` — the upstream wallet is
///      loaded watch-only.  Then `ensure_identity_funding_accounts` for a
///      fresh `IdentityTopUp{3}` must return `Ok`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ensure_identity_funding_accounts_succeeds_on_cold_booted_watch_only_wallet() {
    // ── Boot 1: write wallet-meta sidecar + upstream persister from seed ──

    let temp_dir = tempfile::tempdir().expect("tempdir");
    let seed = crate::test_support::keys::seed();
    let seed_hash = {
        let wallet = crate::model::wallet::Wallet::new_from_seed(
            seed,
            Network::Testnet,
            None,
            None, // no password
        )
        .expect("build wallet");
        let h = wallet.seed_hash();

        let (ctx, sender) = offline_testnet_context_at(temp_dir.path());

        // Register the wallet BEFORE wiring the backend.  register_wallet
        // writes the DET sidecars (seed-envelope vault + wallet-meta), but
        // register_wallet_upstream checks ctx.wallet_backend() and, finding it
        // not yet wired, returns early without spawning the background
        // "wallet_upstream_registration" subtask.  This avoids the concurrency
        // hazard: if the backend were wired first the background subtask would
        // race with the synchronous register_wallet_from_seed call below —
        // both call create_wallet_from_seed_bytes for the same wallet.  The
        // upstream register_wallet inserts into wallet_manager (step A) and into
        // self.wallets (step B) with async work in between; a concurrent caller
        // that arrives between A and B sees WalletAlreadyExists but then
        // get_wallet returns None → WalletNotFound panic.  Under CI load
        // (1000+ concurrent tests) this window is reliably hit.
        ctx.register_wallet(wallet, &seed, WalletOrigin::Fresh)
            .expect("boot 1: ctx.register_wallet");

        // Wire the backend now so the explicit registration below has the
        // upstream persister available.
        ctx.ensure_wallet_backend(sender)
            .await
            .expect("boot 1: ensure_wallet_backend offline");

        // Write the upstream persister synchronously — no background subtask
        // is in flight (we didn't wire the backend when register_wallet ran),
        // so this call is race-free.
        let backend1 = ctx.wallet_backend().expect("boot 1 backend");
        backend1
            .register_wallet_from_seed(&h, &seed, Some(0))
            .await
            .expect("boot 1: upstream register");
        backend1.shutdown().await;

        h
    };
    // ctx is dropped here, releasing app_kv / secret_store file handles.

    // ── Cold-boot copy: avoid file-lock conflicts with lingering subtasks ──
    //
    // The background registration subtask may still hold an Arc<WalletBackend>
    // (and thus an open SqlitePersister handle on temp_dir).  We copy the
    // on-disk state to a fresh path so Boot 2's SqlitePersister::open does
    // not collide with the old one.  Identical on-disk bytes — the fund-
    // routing gate and the persisted manifest are preserved.
    let cold_dir = tempfile::tempdir().expect("cold tempdir");
    copy_dir_recursive(temp_dir.path(), cold_dir.path());

    // ── Boot 2 (cold): load from persister → watch-only upstream wallet ──

    let (ctx2, sender2) = offline_testnet_context_at(cold_dir.path());
    ctx2.ensure_wallet_backend(sender2)
        .await
        .expect("boot 2 (cold): ensure_wallet_backend offline");
    let backend2 = ctx2.wallet_backend().expect("boot 2 backend");

    assert!(
        backend2.is_wallet_registered(&seed_hash),
        "cold boot must load the wallet from the persisted sidecars"
    );

    // `IdentityTopUp{3}` is absent from the account manifest (it is never
    // created by WalletAccountCreationOptions::Default) — so the cold-booted
    // watch-only wallet triggers the provisioning branch.
    //
    // Before the fix: kw.add_account(IdentityTopUp{3}, None)
    //   → "Watch-only wallet has no private key" → Err
    // After the fix: builds a seed wallet, derives the account xpub,
    //   calls kw.add_account(IdentityTopUp{3}, Some(xpub)) → Ok
    let registration_index = 3u32;
    backend2
        .ensure_identity_funding_accounts(&seed_hash, &seed, registration_index)
        .await
        .expect(
            "cold-booted watch-only wallet: IdentityTopUp{3} provisioning must succeed; \
             if 'Watch-only wallet has no private key' appears the fix has been reverted",
        );

    // Idempotent: both accounts now present — second call is a no-op.
    backend2
        .ensure_identity_funding_accounts(&seed_hash, &seed, registration_index)
        .await
        .expect("second call must be idempotent (both accounts already present)");

    backend2.shutdown().await;
}

/// A provisioned identity top-up account must survive a restart.
///
/// `load()` rebuilds `Wallet.accounts` from `account_registrations` alone, and
/// the upstream creator that would otherwise write that row skips it once both
/// in-memory collections already hold the account — which DET's own
/// provisioning puts there first. A memory-only account leaves a restart
/// between an asset-lock broadcast and its consumption unable to re-derive the
/// credit-output path, stranding the lock and the funds in it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_provisioned_identity_topup_account_survives_a_restart() {
    let _guard = backend_reopen_lock().await;
    let source_dir = tempfile::tempdir().expect("source tempdir");
    let seed = crate::test_support::keys::seed();
    let registration_index = 7u32;
    let account_type = dash_sdk::dpp::key_wallet::AccountType::IdentityTopUp {
        registration_index: ChildIndex::new(registration_index).unwrap(),
    };

    let (seed_hash, provisioned) = {
        let wallet =
            crate::model::wallet::Wallet::new_from_seed(seed, Network::Testnet, None, None)
                .expect("build wallet");
        let seed_hash = wallet.seed_hash();

        let (ctx, sender) = offline_testnet_context_at(source_dir.path());
        ctx.register_wallet(wallet, &seed, WalletOrigin::Fresh)
            .expect("register wallet");
        ctx.ensure_wallet_backend(sender)
            .await
            .expect("wire backend offline");
        let backend = ctx.wallet_backend().expect("backend");
        backend
            .register_wallet_from_seed(&seed_hash, &seed, Some(0))
            .await
            .expect("upstream register");
        backend
            .ensure_identity_funding_accounts(&seed_hash, &seed, registration_index)
            .await
            .expect("provision identity funding accounts");
        let provisioned = backend
            .identity_funding_account(&seed_hash, account_type)
            .await
            .expect("probe the provisioned funding account")
            .expect("the top-up account must be live in memory after provisioning");
        backend.shutdown().await;
        (seed_hash, provisioned)
    };

    let cold_dir = tempfile::tempdir().expect("cold tempdir");
    copy_dir_recursive(source_dir.path(), cold_dir.path());

    // The manifest is the only thing `load()` rebuilds `Wallet.accounts` from,
    // so assert the row itself rather than a downstream in-memory effect.
    assert_eq!(
        persisted_account_registration_rows(cold_dir.path(), "identity_topup", registration_index),
        1,
        "the provisioned top-up account must be in the persisted manifest, or a \
         broadcast asset lock cannot be resumed after a restart",
    );

    let (ctx2, sender2) = offline_testnet_context_at(cold_dir.path());
    ctx2.ensure_wallet_backend(sender2)
        .await
        .expect("cold boot must load the persisted wallet");
    let backend2 = ctx2.wallet_backend().expect("backend");
    assert!(
        backend2.is_wallet_registered(&seed_hash),
        "the wallet must still come back registered with the extra account row",
    );

    // A row on disk is only half the contract: the loader has to turn it back
    // into the indexed account both funding-address collections read. A loader
    // that dropped it — or rebuilt it at the wrong index, or from a different
    // xpub — would still leave the asset lock unspendable.
    let restored = backend2
        .identity_funding_account(&seed_hash, account_type)
        .await
        .expect("probe the reloaded funding account")
        .expect("the reloaded wallet must hold the provisioned top-up account");
    assert_eq!(
        restored, provisioned,
        "the reloaded top-up account must match the one provisioned before the restart",
    );

    backend2.shutdown().await;
}

/// The index-less top-up funding account must survive a restart too.
///
/// It reaches the manifest as `identity_topup_unbound` and is the only
/// credit-output source for topping up an identity this wallet does not own.
/// In-process idempotency proves nothing about a cold boot: if the row is
/// missing, upstream's presence guards make the next launch skip the write
/// again and the account stays memory-only forever.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unbound_topup_funding_account_survives_a_restart() {
    let _guard = backend_reopen_lock().await;
    let source_dir = tempfile::tempdir().expect("source tempdir");
    let seed = crate::test_support::keys::seed();
    let account_type = dash_sdk::dpp::key_wallet::AccountType::IdentityTopUpNotBoundToIdentity;

    let (seed_hash, provisioned) = {
        let wallet =
            crate::model::wallet::Wallet::new_from_seed(seed, Network::Testnet, None, None)
                .expect("build wallet");
        let seed_hash = wallet.seed_hash();

        let (ctx, sender) = offline_testnet_context_at(source_dir.path());
        ctx.register_wallet(wallet, &seed, WalletOrigin::Fresh)
            .expect("register wallet");
        ctx.ensure_wallet_backend(sender)
            .await
            .expect("wire backend offline");
        let backend = ctx.wallet_backend().expect("backend");
        backend
            .register_wallet_from_seed(&seed_hash, &seed, Some(0))
            .await
            .expect("upstream register");
        backend
            .ensure_unbound_topup_funding_account(&seed_hash, &seed)
            .await
            .expect("provision the index-less top-up account");
        let provisioned = backend
            .identity_funding_account(&seed_hash, account_type)
            .await
            .expect("probe the provisioned funding account")
            .expect("the index-less top-up account must be live in memory");
        backend.shutdown().await;
        (seed_hash, provisioned)
    };

    let cold_dir = tempfile::tempdir().expect("cold tempdir");
    copy_dir_recursive(source_dir.path(), cold_dir.path());

    assert_eq!(
        persisted_account_registration_rows(cold_dir.path(), "identity_topup_unbound", 0),
        1,
        "the index-less top-up account must be in the persisted manifest, or a \
         top-up of an identity this wallet does not own cannot be resumed",
    );

    let (ctx2, sender2) = offline_testnet_context_at(cold_dir.path());
    ctx2.ensure_wallet_backend(sender2)
        .await
        .expect("cold boot must load the persisted wallet");
    let backend2 = ctx2.wallet_backend().expect("backend");
    let restored = backend2
        .identity_funding_account(&seed_hash, account_type)
        .await
        .expect("probe the reloaded funding account")
        .expect("the reloaded wallet must hold the index-less top-up account");
    assert_eq!(
        restored, provisioned,
        "the reloaded index-less top-up account must match the one provisioned \
         before the restart",
    );

    backend2.shutdown().await;
}

/// Rows in the persisted `account_registrations` manifest for one account
/// type / index across every wallet — what `load()` rebuilds
/// `Wallet.accounts` from.
fn persisted_account_registration_rows(
    data_dir: &std::path::Path,
    account_type: &str,
    account_index: u32,
) -> i64 {
    persisted_account_registration_rows_for(data_dir, None, account_type, account_index)
}

/// As [`persisted_account_registration_rows`], but scoped to one upstream
/// `wallet_id` when given. Multi-wallet tests must scope: the manifest is
/// shared, so an unscoped count cannot tell whose registration it found.
fn persisted_account_registration_rows_for(
    data_dir: &std::path::Path,
    wallet_id: Option<[u8; 32]>,
    account_type: &str,
    account_index: u32,
) -> i64 {
    let conn = rusqlite::Connection::open_with_flags(
        wallet_database_path(data_dir, Network::Testnet),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .expect("open persisted store");
    match wallet_id {
        Some(wallet_id) => conn
            .query_row(
                "SELECT COUNT(*) FROM account_registrations \
                 WHERE wallet_id = ?1 AND account_type = ?2 AND account_index = ?3",
                rusqlite::params![&wallet_id[..], account_type, account_index],
                |row| row.get(0),
            )
            .expect("count persisted account registrations for wallet"),
        None => conn
            .query_row(
                "SELECT COUNT(*) FROM account_registrations \
                 WHERE account_type = ?1 AND account_index = ?2",
                rusqlite::params![account_type, account_index],
                |row| row.get(0),
            )
            .expect("count persisted account registrations"),
    }
}

/// A shielded viewing-key row that will not decode fails the whole seedless
/// cold boot, with the dedicated fatal local-data error naming the column.
///
/// Upstream gates every tolerated decode failure on `LoadPolicy`, which
/// defaults to `Strict` — a row that will not decode aborts `load()` rather
/// than being skipped, so no wallet in the file comes up half-formed. DET
/// opens its persister under that default and therefore fails closed here.
/// Graceful degradation (retrying the load under `LoadPolicy::Recovery` for
/// read-only access) is deliberately not covered: it does not exist yet.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cold_boot_fails_closed_on_a_corrupt_fvk_row() {
    use platform_wallet::changeset::{PersistenceError, PersistenceErrorKind};
    use platform_wallet::error::PlatformWalletError;

    let _guard = backend_reopen_lock().await;
    let source_dir = tempfile::tempdir().expect("source tempdir");
    let corrupt_seed = crate::test_support::keys::seed();
    let healthy_seed = crate::test_support::keys::seed();

    // The seed hashes matter only inside the fixture block below; the strict
    // load fails before any wallet is registered, so nothing outside reads them.
    let (corrupt_wallet_id, healthy_wallet_id) = {
        let password = Secret::new("cold-boot-fvk-password");
        let corrupt_wallet = crate::model::wallet::Wallet::new_from_seed(
            corrupt_seed,
            Network::Testnet,
            Some("corrupt-fvk".to_string()),
            Some(&password),
        )
        .expect("build corrupt-fixture wallet");
        let corrupt_hash = corrupt_wallet.seed_hash();
        let healthy_wallet = crate::model::wallet::Wallet::new_from_seed(
            healthy_seed,
            Network::Testnet,
            Some("healthy-fvk".to_string()),
            Some(&password),
        )
        .expect("build healthy wallet");
        let healthy_hash = healthy_wallet.seed_hash();
        let (ctx, sender) = offline_testnet_context_at(source_dir.path());

        ctx.register_wallet(corrupt_wallet, &corrupt_seed, WalletOrigin::Fresh)
            .expect("register corrupt-fixture DET wallet");
        ctx.register_wallet(healthy_wallet, &healthy_seed, WalletOrigin::Fresh)
            .expect("register healthy DET wallet");
        ctx.ensure_wallet_backend(sender)
            .await
            .expect("wire boot-1 backend");
        let backend = ctx.wallet_backend().expect("boot-1 backend");

        backend
            .register_wallet_from_seed(&corrupt_hash, &corrupt_seed, Some(0))
            .await
            .expect("persist corrupt-fixture upstream wallet");
        backend
            .register_wallet_from_seed(&healthy_hash, &healthy_seed, Some(0))
            .await
            .expect("persist healthy upstream wallet");
        backend
            .ensure_shielded_bound(&corrupt_hash, &corrupt_seed)
            .await
            .expect("persist corrupt-fixture viewing key");
        backend
            .ensure_shielded_bound(&healthy_hash, &healthy_seed)
            .await
            .expect("persist healthy viewing key");
        assert!(
            backend
                .bind_shielded_from_persisted_for_test(&corrupt_hash)
                .await
                .expect("read corrupt-fixture viewing key before corruption"),
            "precondition: the first wallet has a restorable FVK"
        );
        assert!(
            backend
                .bind_shielded_from_persisted_for_test(&healthy_hash)
                .await
                .expect("read healthy viewing key"),
            "precondition: the second wallet has a restorable FVK"
        );
        let corrupt_wallet_id = backend
            .registered_wallet_id(&corrupt_hash)
            .expect("corrupt-fixture upstream wallet id");
        let healthy_wallet_id = backend
            .registered_wallet_id(&healthy_hash)
            .expect("healthy upstream wallet id");

        let persister_path = wallet_database_path(source_dir.path(), Network::Testnet);
        let connection = rusqlite::Connection::open_with_flags(
            &persister_path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .expect("open boot-1 persister inspection connection");
        for wallet_id in [corrupt_wallet_id, healthy_wallet_id] {
            let count = connection
                .query_row(
                    "SELECT COUNT(*) FROM shielded_viewing_keys WHERE wallet_id = ?1",
                    [wallet_id.as_slice()],
                    |row| row.get::<_, i64>(0),
                )
                .expect("count boot-1 viewing keys");
            assert_eq!(count, 1, "precondition: each wallet has one FVK row");
        }
        drop(connection);

        backend.shutdown().await;
        let _ = ctx.subtasks.shutdown_async().await;
        (corrupt_wallet_id, healthy_wallet_id)
    };

    let cold_dir = tempfile::tempdir().expect("cold tempdir");
    copy_dir_recursive(source_dir.path(), cold_dir.path());
    let persister_path = wallet_database_path(cold_dir.path(), Network::Testnet);
    let connection =
        rusqlite::Connection::open(&persister_path).expect("open cold-boot persister fixture");
    assert_eq!(
        connection
            .execute(
                "UPDATE shielded_viewing_keys SET viewing_key = X'00' WHERE wallet_id = ?1",
                [corrupt_wallet_id.as_slice()],
            )
            .expect("corrupt one persisted viewing key"),
        1,
        "the corruption fixture must update exactly one FVK row"
    );
    drop(connection);

    assert_ne!(
        corrupt_wallet_id, healthy_wallet_id,
        "fixture wallets must have distinct upstream ids"
    );

    let (ctx, sender) = offline_testnet_context_at(cold_dir.path());
    let error = ctx
        .ensure_wallet_backend(sender)
        .await
        .expect_err("a corrupt FVK row must fail the strict cold-boot load");

    // Assert the whole chain, not just the outer variant: the boot classifier
    // only maps a `Fatal` backend load failure onto the dedicated error, and
    // the column label is what says WHICH row aborted the load.
    let TaskError::WalletLocalDataLoadFailed { source } = &error else {
        panic!("fatal persisted-wallet corruption must use the dedicated error, got: {error:?}");
    };
    let PlatformWalletError::PersisterLoad(PersistenceError::Backend { kind, source }) =
        source.as_ref()
    else {
        panic!("the corrupt row must surface as a persister load failure, got: {source:?}");
    };
    assert_eq!(
        *kind,
        PersistenceErrorKind::Fatal,
        "a row that will not decode is not retryable"
    );
    let storage = source
        .downcast_ref::<platform_wallet_storage::WalletStorageError>()
        .expect("the SQLite backend boxes a typed WalletStorageError");
    assert!(
        matches!(
            storage,
            platform_wallet_storage::WalletStorageError::BlobDecode { reason }
                if *reason == "shielded_viewing_keys.viewing_key"
        ),
        "the error must name the column that failed to decode, got: {storage:?}"
    );

    assert!(
        ctx.wallet_backend().is_err(),
        "a failed load must leave no half-wired backend behind"
    );
    let _ = ctx.subtasks.shutdown_async().await;
}

/// A corrupt persisted Core transaction must surface the dedicated fatal
/// local-data load error during seedless cold boot.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cold_boot_surfaces_typed_error_when_persisted_transaction_txid_is_corrupt() {
    use dash_sdk::dpp::dashcore::{BlockHash, Transaction};
    use dash_sdk::dpp::key_wallet::account::{AccountType, StandardAccountType};
    use dash_sdk::dpp::key_wallet::managed_account::transaction_record::{
        TransactionDirection, TransactionRecord,
    };
    use dash_sdk::dpp::key_wallet::transaction_checking::BlockInfo;
    use dash_sdk::dpp::key_wallet::transaction_checking::transaction_router::TransactionType;
    use platform_wallet::changeset::{
        CoreChangeSet, PlatformWalletChangeSet, PlatformWalletPersistence,
    };
    use platform_wallet_storage::{SqlitePersister, SqlitePersisterConfig};

    let _guard = backend_reopen_lock().await;
    let source_dir = tempfile::tempdir().expect("source tempdir");
    let seed = crate::test_support::keys::seed();

    let (_seed_hash, wallet_id) = {
        let wallet =
            crate::model::wallet::Wallet::new_from_seed(seed, Network::Testnet, None, None)
                .expect("build wallet");
        let seed_hash = wallet.seed_hash();
        let (ctx, sender) = offline_testnet_context_at(source_dir.path());

        ctx.register_wallet(wallet, &seed, WalletOrigin::Fresh)
            .expect("persist DET wallet sidecars");
        ctx.ensure_wallet_backend(sender)
            .await
            .expect("wire boot-1 backend");
        let backend = ctx.wallet_backend().expect("boot-1 backend");
        backend
            .register_wallet_from_seed(&seed_hash, &seed, Some(0))
            .await
            .expect("persist upstream wallet");
        let wallet_id = backend
            .registered_wallet_id(&seed_hash)
            .expect("registered upstream wallet id");
        backend.shutdown().await;
        let _ = ctx.subtasks.shutdown_async().await;
        (seed_hash, wallet_id)
    };

    let timestamp = 1_720_000_123u32;
    let transaction = Transaction {
        version: 1,
        lock_time: 17,
        input: Vec::new(),
        output: Vec::new(),
        special_transaction_payload: None,
    };
    let record = TransactionRecord::new(
        transaction,
        AccountType::Standard {
            index: ChildIndex::ZERO,
            standard_account_type: StandardAccountType::BIP44Account,
        },
        dash_sdk::dpp::key_wallet::transaction_checking::TransactionContext::InBlock(
            BlockInfo::new(42, BlockHash::from_byte_array([0x42; 32]), timestamp),
        ),
        TransactionType::Standard,
        TransactionDirection::Incoming,
        Vec::new(),
        Vec::new(),
        250_000,
    );
    let cold_dir = tempfile::tempdir().expect("cold tempdir");
    copy_dir_recursive(source_dir.path(), cold_dir.path());

    let persister_path = wallet_database_path(cold_dir.path(), Network::Testnet);
    let persister = SqlitePersister::open(SqlitePersisterConfig::new(&persister_path))
        .expect("reopen upstream persister");
    persister
        .store(
            wallet_id,
            PlatformWalletChangeSet {
                core: Some(CoreChangeSet {
                    records: vec![record],
                    ..Default::default()
                }),
                ..Default::default()
            },
        )
        .expect("persist transaction record");
    persister
        .flush(wallet_id)
        .expect("flush transaction record");
    drop(persister);

    let connection = rusqlite::Connection::open(&persister_path)
        .expect("open upstream persister for corruption fixture");
    connection
        .execute(
            "INSERT INTO core_transactions \
                (wallet_id, txid, height, block_hash, block_time, finalized, record_blob) \
             SELECT wallet_id, X'A1', height, block_hash, block_time, finalized, record_blob \
             FROM core_transactions WHERE wallet_id = ?1 LIMIT 1",
            [wallet_id.as_slice()],
        )
        .expect("insert invalid-width transaction id");
    drop(connection);

    let (ctx, sender) = offline_testnet_context_at(cold_dir.path());
    let error = ctx
        .ensure_wallet_backend(sender)
        .await
        .expect_err("corrupt persisted transaction id must fail cold-boot loading");
    assert!(
        matches!(error, TaskError::WalletLocalDataLoadFailed { .. }),
        "fatal persisted-wallet corruption must use the dedicated error, got: {error:?}"
    );
}

/// Build a minimal basic identity for manager-reconcile tests — only its
/// id() and (empty) public_keys() are read by `add_identity`.
fn basic_test_identity() -> dash_sdk::dpp::identity::Identity {
    use dash_sdk::dpp::identity::Identity;
    use dash_sdk::dpp::version::PlatformVersion;
    use dash_sdk::platform::Identifier;
    Identity::create_basic_identity(Identifier::random(), PlatformVersion::latest())
        .expect("basic identity")
}

/// Wrap a basic identity in a minimal wallet-owned `QualifiedIdentity` for
/// sidecar-reconcile tests.
fn wallet_owned_qualified_identity(
    wallet_index: Option<u32>,
) -> crate::model::qualified_identity::QualifiedIdentity {
    use crate::model::qualified_identity::encrypted_key_storage::KeyStorage;
    use crate::model::qualified_identity::{IdentityStatus, IdentityType, QualifiedIdentity};
    QualifiedIdentity {
        identity: basic_test_identity(),
        associated_voter_identity: None,
        associated_operator_identity: None,
        associated_owner_key_id: None,
        identity_type: IdentityType::User,
        alias: None,
        private_keys: KeyStorage::default(),
        dpns_names: vec![],
        associated_wallets: std::collections::BTreeMap::new(),
        secret_access: None,
        wallet_index,
        top_ups: std::collections::BTreeMap::new(),
        status: IdentityStatus::Active,
        network: Network::Testnet,
    }
}

/// `ensure_identity_managed` on a wallet that is not upstream-registered
/// fails with `WalletNotLoaded` (and the reconcile driver logs-and-skips it
/// rather than aborting).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ensure_identity_managed_unregistered_wallet_is_wallet_not_loaded() {
    let (ctx, sender, _tmp) = offline_testnet_context();
    ctx.ensure_wallet_backend(sender)
        .await
        .expect("ensure_wallet_backend should succeed offline");
    let backend = ctx.wallet_backend().expect("backend wired");

    let unknown_seed: WalletSeedHash = [0x5Au8; 32];
    let identity = basic_test_identity();
    let err = backend
        .ensure_identity_managed(&unknown_seed, &identity, 0)
        .await
        .expect_err("an unregistered wallet must not resolve");
    assert!(
        matches!(err, TaskError::WalletNotLoaded { .. }),
        "expected WalletNotLoaded, got: {err:?}"
    );

    backend.shutdown().await;
}

/// Both `WalletNotLoaded` sites must name the wallet they are about: the
/// typed field carries the label and the user-facing message repeats it.
fn assert_wallet_not_loaded_named(err: &TaskError, expected_label: &str) {
    match err {
        TaskError::WalletNotLoaded { wallet_label } => {
            assert_eq!(wallet_label, expected_label, "wrong wallet named")
        }
        other => panic!("expected WalletNotLoaded, got {other:?}"),
    }
    assert!(
        err.to_string().contains(expected_label),
        "message must name the wallet ({expected_label}), got: {err}"
    );
}

/// With several wallets loaded, a `WalletNotLoaded` from either construction
/// site (`resolve_wallet` async, `monitored_receive_addresses` sync) names the
/// affected wallet by its alias — the user can tell which wallet to wait for.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn wallet_not_loaded_names_the_wallet_by_alias() {
    let (ctx, sender, _tmp) = offline_testnet_context();
    ctx.ensure_wallet_backend(sender)
        .await
        .expect("ensure_wallet_backend should succeed offline");
    let backend = ctx.wallet_backend().expect("backend wired");

    // A loaded sibling wallet, so the error cannot name "the only wallet".
    let loaded_seed = crate::test_support::keys::seed();
    let loaded_hash = Wallet::new_from_seed(loaded_seed, Network::Testnet, None, None)
        .expect("build wallet")
        .seed_hash();
    backend
        .register_wallet_from_seed(&loaded_hash, &loaded_seed, None)
        .await
        .expect("register the sibling wallet");

    // The wallet under test: known by its meta sidecar, absent from `id_map`.
    let pending_hash: WalletSeedHash = [0x7Bu8; 32];
    backend
        .wallet_meta()
        .set(
            Network::Testnet,
            &pending_hash,
            &WalletMeta {
                alias: "paycheque".into(),
                ..Default::default()
            },
        )
        .expect("persist wallet meta");

    let err = backend
        .ensure_identity_managed(&pending_hash, &basic_test_identity(), 0)
        .await
        .expect_err("a wallet missing from id_map must not resolve");
    assert_wallet_not_loaded_named(&err, "paycheque");

    let err = backend
        .monitored_receive_addresses(&pending_hash)
        .expect_err("a wallet missing from id_map has no monitored addresses");
    assert_wallet_not_loaded_named(&err, "paycheque");

    backend.shutdown().await;
}

/// An unnamed wallet still gets identified: the label falls back to the same
/// truncated seed-hash hex `SeedLengthInvalid` uses (12 hex chars + ellipsis).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn wallet_not_loaded_falls_back_to_truncated_seed_hash_when_unnamed() {
    let (ctx, sender, _tmp) = offline_testnet_context();
    ctx.ensure_wallet_backend(sender)
        .await
        .expect("ensure_wallet_backend should succeed offline");
    let backend = ctx.wallet_backend().expect("backend wired");

    // No alias in the sidecar (and, for the second case below, no sidecar row
    // at all) — both degrade to the hex label, never to an unnamed error.
    let unnamed_hash: WalletSeedHash = [0x9Eu8; 32];
    backend
        .wallet_meta()
        .set(Network::Testnet, &unnamed_hash, &WalletMeta::default())
        .expect("persist wallet meta");

    let err = backend
        .ensure_identity_managed(&unnamed_hash, &basic_test_identity(), 0)
        .await
        .expect_err("a wallet missing from id_map must not resolve");
    assert_wallet_not_loaded_named(&err, "9e9e9e9e9e9e…");

    let no_meta_hash: WalletSeedHash = [0xC4u8; 32];
    let err = backend
        .monitored_receive_addresses(&no_meta_hash)
        .expect_err("a wallet missing from id_map has no monitored addresses");
    assert_wallet_not_loaded_named(&err, "c4c4c4c4c4c4…");

    backend.shutdown().await;
}

/// Put a password-protected wallet into the wallet registry without
/// registering it with the backend. `locked` leaves it the way a cold boot
/// hydrates it; otherwise it is open, as after its unlock.
fn insert_unregistered_protected_wallet(
    ctx: &AppContext,
    seed_byte: u8,
    alias: &str,
    locked: bool,
) -> WalletSeedHash {
    let mut wallet = Wallet::new_from_seed(
        crate::test_support::keys::labelled_seed(
            "context::wallet_lifecycle::tests::locked_wallet",
            seed_byte.into(),
        ),
        Network::Testnet,
        Some(alias.to_string()),
        Some(&Secret::new("a long enough password")),
    )
    .expect("build protected wallet");
    if locked {
        wallet.wallet_seed.close();
    }
    let seed_hash = wallet.seed_hash();
    ctx.wallet_context()
        .insert_test_wallet(seed_hash, Arc::new(RwLock::new(wallet)));
    seed_hash
}

/// The message for a locked wallet must be true and name the wallet: it says
/// the wallet is locked and how to fix that, never that it is still loading.
fn assert_wallet_locked_named(err: &TaskError, expected_label: &str) {
    match err {
        TaskError::WalletLockedNotLoaded { wallet_label } => {
            assert_eq!(wallet_label, expected_label, "wrong wallet named")
        }
        other => panic!("expected WalletLockedNotLoaded, got {other:?}"),
    }
    assert_eq!(
        err.to_string(),
        format!(
            "The wallet \"{expected_label}\" is locked. Unlock it with its password and try again."
        ),
    );
}

/// A password-protected wallet that is still locked is not "still loading":
/// waiting never registers it, only unlocking does. Both construction sites
/// (`resolve_wallet` async, `monitored_receive_addresses` sync) say so.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn locked_protected_wallet_is_reported_as_locked_not_as_loading() {
    let (ctx, sender, _tmp) = offline_testnet_context();
    ctx.ensure_wallet_backend(sender)
        .await
        .expect("ensure_wallet_backend should succeed offline");
    let backend = ctx.wallet_backend().expect("backend wired");

    let locked = insert_unregistered_protected_wallet(&ctx, 0x31, "holiday fund", true);

    let err = backend
        .ensure_identity_managed(&locked, &basic_test_identity(), 0)
        .await
        .expect_err("a locked wallet is not registered and must not resolve");
    assert_wallet_locked_named(&err, "holiday fund");

    let err = backend
        .monitored_receive_addresses(&locked)
        .expect_err("a locked wallet has no monitored addresses");
    assert_wallet_locked_named(&err, "holiday fund");

    backend.shutdown().await;
}

/// Once unlocked, a protected wallet that has not finished registering is
/// loading: "unlock it" would point the user at a wallet that is already
/// unlocked, while waiting is exactly what resolves it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unlocked_protected_wallet_still_registering_is_reported_as_loading() {
    let (ctx, sender, _tmp) = offline_testnet_context();
    ctx.ensure_wallet_backend(sender)
        .await
        .expect("ensure_wallet_backend should succeed offline");
    let backend = ctx.wallet_backend().expect("backend wired");

    let unlocked = insert_unregistered_protected_wallet(&ctx, 0x32, "rainy day", false);

    let err = backend
        .ensure_identity_managed(&unlocked, &basic_test_identity(), 0)
        .await
        .expect_err("an unregistered wallet must not resolve");
    assert_wallet_not_loaded_named(&err, "rainy day");

    let err = backend
        .monitored_receive_addresses(&unlocked)
        .expect_err("an unregistered wallet has no monitored addresses");
    assert_wallet_not_loaded_named(&err, "rainy day");

    backend.shutdown().await;
}

/// The error path runs under whatever the caller already holds, so it must
/// never wait on the wallet's own lock. With that lock held for writing the
/// call still returns, falling back to the "still loading" wording.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn naming_an_unregistered_wallet_never_waits_on_its_lock() {
    let (ctx, sender, _tmp) = offline_testnet_context();
    ctx.ensure_wallet_backend(sender)
        .await
        .expect("ensure_wallet_backend should succeed offline");
    let backend = ctx.wallet_backend().expect("backend wired");

    let locked = insert_unregistered_protected_wallet(&ctx, 0x33, "college fund", true);
    let wallet = ctx
        .wallet_context()
        .hd_wallet(&locked)
        .expect("wallet in the registry");

    let held = wallet.write().expect("wallet lock");
    let (tx, rx) = std::sync::mpsc::channel();
    let probe = Arc::clone(&backend);
    std::thread::spawn(move || {
        let _ = tx.send(probe.monitored_receive_addresses(&locked));
    });
    let result = rx
        .recv_timeout(std::time::Duration::from_secs(10))
        .expect("the error must be built without waiting on the wallet lock");
    drop(held);

    let err = result.expect_err("an unregistered wallet has no monitored addresses");
    assert_wallet_not_loaded_named(&err, "college fund");

    backend.shutdown().await;
}

/// `ensure_identity_managed` registers a previously-unknown identity (→
/// `true`), then a second call is a no-op (→ `false`). Runs with no secret
/// session promoted, proving the reconcile is seed-free / locked-safe.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ensure_identity_managed_registers_then_noops_while_locked() {
    let (ctx, sender, _tmp) = offline_testnet_context();
    ctx.ensure_wallet_backend(sender)
        .await
        .expect("ensure_wallet_backend should succeed offline");
    let backend = ctx.wallet_backend().expect("backend wired");

    let seed = crate::test_support::keys::seed();
    let wallet = crate::model::wallet::Wallet::new_from_seed(seed, Network::Testnet, None, None)
        .expect("build wallet");
    let seed_hash = wallet.seed_hash();
    backend
        .register_wallet_from_seed(&seed_hash, &seed, None)
        .await
        .expect("register wallet with upstream manager");

    let identity = basic_test_identity();

    // No secret session is open here — the wallet is effectively locked.
    let first = backend
        .ensure_identity_managed(&seed_hash, &identity, 0)
        .await
        .expect("registering a new identity must succeed while locked");
    assert!(first, "first call newly registers the identity");

    let second = backend
        .ensure_identity_managed(&seed_hash, &identity, 0)
        .await
        .expect("second call must be idempotent");
    assert!(!second, "second call is a no-op (already managed)");

    backend.shutdown().await;
}

/// `reconcile_managed_identities` registers exactly the wallet-owned
/// identities (`wallet_index.is_some()` and matching `seed_hash`) and leaves
/// index-less sidecar entries alone — proven via the idempotent
/// `ensure_identity_managed` (already-managed → `false`, never-managed →
/// `true`).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reconcile_managed_identities_registers_only_wallet_owned() {
    let (ctx, sender, _tmp) = offline_testnet_context();
    ctx.ensure_wallet_backend(sender)
        .await
        .expect("ensure_wallet_backend should succeed offline");
    let backend = ctx.wallet_backend().expect("backend wired");

    let seed = crate::test_support::keys::seed();
    let wallet = crate::model::wallet::Wallet::new_from_seed(seed, Network::Testnet, None, None)
        .expect("build wallet");
    let seed_hash = wallet.seed_hash();
    backend
        .register_wallet_from_seed(&seed_hash, &seed, None)
        .await
        .expect("register wallet with upstream manager");

    // Two wallet-owned identities (should be reconciled) and one index-less
    // identity (should be skipped by the `wallet_index.is_some()` filter).
    let owned_a = wallet_owned_qualified_identity(Some(0));
    let owned_b = wallet_owned_qualified_identity(Some(1));
    let detached = wallet_owned_qualified_identity(None);
    ctx.insert_local_qualified_identity(&owned_a, &Some((seed_hash, 0)))
        .expect("insert owned_a");
    ctx.insert_local_qualified_identity(&owned_b, &Some((seed_hash, 1)))
        .expect("insert owned_b");
    ctx.insert_local_qualified_identity(&detached, &None)
        .expect("insert detached");

    ctx.reconcile_managed_identities(&backend, &seed_hash).await;

    // The two wallet-owned identities are now managed → ensure is a no-op.
    assert!(
        !backend
            .ensure_identity_managed(&seed_hash, &owned_a.identity, 0)
            .await
            .expect("owned_a"),
        "wallet-owned identity A must already be managed after reconcile"
    );
    assert!(
        !backend
            .ensure_identity_managed(&seed_hash, &owned_b.identity, 1)
            .await
            .expect("owned_b"),
        "wallet-owned identity B must already be managed after reconcile"
    );
    // The index-less identity was skipped → ensure newly registers it.
    assert!(
        backend
            .ensure_identity_managed(&seed_hash, &detached.identity, 0)
            .await
            .expect("detached"),
        "index-less identity must have been skipped by the reconcile filter"
    );

    backend.shutdown().await;
}

/// A wallet-owned identity stored after its wallet bootstrapped missed the
/// bootstrap reconcile; any DashPay task must register it before running.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dashpay_task_registers_identity_stored_after_wallet_bootstrap() {
    use crate::backend_task::dashpay::DashPayTask;

    let (ctx, sender, _tmp) = offline_testnet_context();
    ctx.ensure_wallet_backend(sender)
        .await
        .expect("ensure_wallet_backend should succeed offline");
    let backend = ctx.wallet_backend().expect("backend wired");
    let (seed_hash, _wallet) =
        register_test_wallet(&ctx, &backend, crate::test_support::keys::seed(), "late").await;

    let owned = wallet_owned_qualified_identity(Some(0));
    ctx.insert_local_qualified_identity(&owned, &Some((seed_hash, 0)))
        .expect("insert wallet-owned identity");

    // The task's own result is irrelevant here; only the registration matters.
    let _ = ctx
        .run_dashpay_task(
            DashPayTask::LoadContactsOffline {
                identity: owned.clone(),
            },
            &ctx.sdk(),
        )
        .await;

    assert!(
        !backend
            .ensure_identity_managed(&seed_hash, &owned.identity, 0)
            .await
            .expect("identity lookup"),
        "the DashPay task must have registered the identity with its wallet"
    );

    backend.shutdown().await;
}

/// A masternode/evonode `QualifiedIdentity` — no wallet association, the
/// shape `insert_local_qualified_identity(.., &None)` persists.
fn masternode_qualified_identity() -> crate::model::qualified_identity::QualifiedIdentity {
    let mut qi = wallet_owned_qualified_identity(None);
    qi.identity_type = crate::model::qualified_identity::IdentityType::Evonode;
    qi.alias = Some("hp-masternode-1".to_string());
    qi
}

fn identity_id_of(
    qi: &crate::model::qualified_identity::QualifiedIdentity,
) -> dash_sdk::platform::Identifier {
    use dash_sdk::dpp::identity::accessors::IdentityGettersV0;
    qi.identity.id()
}

/// Register a wallet with the upstream manager and hand back its `WalletId`.
async fn register_backend_only_test_wallet(
    backend: &WalletBackend,
    seed: [u8; 64],
) -> (
    WalletSeedHash,
    platform_wallet::wallet::platform_wallet::WalletId,
) {
    let wallet = crate::model::wallet::Wallet::new_from_seed(seed, Network::Testnet, None, None)
        .expect("build wallet");
    let seed_hash = wallet.seed_hash();
    backend
        .register_wallet_from_seed(&seed_hash, &seed, None)
        .await
        .expect("register wallet with upstream manager");
    let wallet_id = backend
        .registered_wallet_id(&seed_hash)
        .expect("wallet registered upstream");
    (seed_hash, wallet_id)
}

/// Storing a masternode identity mirrors it into the wallet store's unowned
/// scope, where the dedicated accessor — not any wallet's state — reads it back.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn storing_a_wallet_less_identity_registers_it_as_unowned() {
    let (ctx, sender, _tmp) = offline_testnet_context();
    ctx.ensure_wallet_backend(sender)
        .await
        .expect("ensure_wallet_backend should succeed offline");
    let backend = ctx.wallet_backend().expect("backend wired");

    let node = masternode_qualified_identity();
    let node_id = identity_id_of(&node);
    ctx.insert_local_qualified_identity(&node, &None)
        .expect("insert masternode identity");

    assert!(
        backend
            .unowned_identity_ids()
            .expect("read unowned identities")
            .contains(&node_id),
        "a stored wallet-less identity must be registered in the unowned scope"
    );

    // Re-storing the same node is a no-op, not a duplicate or an error.
    ctx.insert_local_qualified_identity(&node, &None)
        .expect("re-insert masternode identity");
    assert_eq!(
        backend
            .unowned_identity_ids()
            .expect("read unowned identities")
            .len(),
        1,
        "re-storing the same node must not add a second registration"
    );

    backend.shutdown().await;
}

/// "Wallet-less" is not synonymous with "masternode/evonode": a wallet-less
/// `IdentityType::User` — the case `insert_local_qualified_identity` flags
/// with a `warn`-level "needs investigating" log as unexpected, e.g. a
/// foreign identity looked up by id or DPNS name — is mirrored into the
/// unowned scope exactly like a node identity is.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_wallet_less_user_identity_is_mirrored_unowned_too() {
    let (ctx, sender, _tmp) = offline_testnet_context();
    ctx.ensure_wallet_backend(sender)
        .await
        .expect("ensure_wallet_backend should succeed offline");
    let backend = ctx.wallet_backend().expect("backend wired");

    let orphan = wallet_owned_qualified_identity(None);
    let orphan_id = identity_id_of(&orphan);
    ctx.insert_local_qualified_identity(&orphan, &None)
        .expect("insert wallet-less user identity");

    assert!(
        backend
            .unowned_identity_ids()
            .expect("read unowned identities")
            .contains(&orphan_id),
        "a wallet-less User identity must be mirrored unowned too, not only \
         masternode/evonode nodes"
    );

    backend.shutdown().await;
}

/// A wallet-owned identity stays out of the unowned scope: it belongs to its
/// wallet, and an unowned row would be claimed by the first wallet to flush it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn storing_a_wallet_owned_identity_does_not_register_it_as_unowned() {
    let (ctx, sender, _tmp) = offline_testnet_context();
    ctx.ensure_wallet_backend(sender)
        .await
        .expect("ensure_wallet_backend should succeed offline");
    let backend = ctx.wallet_backend().expect("backend wired");
    let (seed_hash, _) =
        register_backend_only_test_wallet(&backend, crate::test_support::keys::seed()).await;

    let owned = wallet_owned_qualified_identity(Some(0));
    ctx.insert_local_qualified_identity(&owned, &Some((seed_hash, 0)))
        .expect("insert wallet-owned identity");

    assert!(
        backend
            .unowned_identity_ids()
            .expect("read unowned identities")
            .is_empty(),
        "a wallet-owned identity must never enter the unowned scope"
    );

    backend.shutdown().await;
}

/// The dangerous path `storing_a_wallet_owned_identity_does_not_register_it_as_unowned`
/// doesn't reach: `insert_local_qualified_identity(&qi, &None)` against an
/// identity that is ALREADY wallet-owned upstream. This is safe only because
/// upstream's out-of-wallet upsert guards on `wallet_id IS NULL OR wallet_id
/// IS excluded.wallet_id` and skips the row rather than erroring — nothing in
/// DET pins that guarantee anywhere else, so this test is the one that would
/// notice an upstream change to it.
///
/// The sidecar must not record the downgrade either: upstream skipping the
/// row means no unowned mirror exists, so a `wallet_hash: None` record would
/// sit under that wallet's `ON DELETE CASCADE` while claiming to be safe
/// from it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn none_insert_of_a_wallet_owned_identity_does_not_disturb_the_upstream_row() {
    let (ctx, sender, _tmp) = offline_testnet_context();
    ctx.ensure_wallet_backend(sender)
        .await
        .expect("ensure_wallet_backend should succeed offline");
    let backend = ctx.wallet_backend().expect("backend wired");
    let (seed_hash, _) =
        register_backend_only_test_wallet(&backend, crate::test_support::keys::seed()).await;

    let owned = wallet_owned_qualified_identity(Some(0));
    let owned_id = identity_id_of(&owned);
    ctx.insert_local_qualified_identity(&owned, &Some((seed_hash, 0)))
        .expect("insert wallet-owned identity");
    backend
        .ensure_identity_managed(&seed_hash, &owned.identity, 0)
        .await
        .expect("register with the upstream wallet manager");
    assert_eq!(
        backend
            .resolved_managed_identity_id(&seed_hash, &owned_id)
            .await,
        Some(owned_id),
        "precondition: the identity is managed by its owning wallet upstream"
    );

    ctx.insert_local_qualified_identity(&owned, &None)
        .expect("re-insert with no wallet info");

    assert!(
        !backend
            .unowned_identity_ids()
            .expect("read unowned identities")
            .contains(&owned_id),
        "an already wallet-owned identity must not enter the unowned scope"
    );
    assert_eq!(
        backend
            .resolved_managed_identity_id(&seed_hash, &owned_id)
            .await,
        Some(owned_id),
        "the upstream wallet-owned row must be unaffected by the &None re-insert"
    );
    assert_eq!(
        ctx.stored_identity_wallet_link(&owned_id)
            .expect("read the sidecar wallet link"),
        Some((seed_hash, 0)),
        "the sidecar must keep the wallet association it could not durably give up"
    );

    backend.shutdown().await;
}

/// Removing a wallet must delete no DET record that DET itself reports as
/// wallet-less. The shape that breaks it is a `&None` insert over an identity
/// upstream still holds under a wallet: upstream's out-of-wallet upsert skips
/// that row, so a sidecar recording `wallet_hash: None` anyway would live
/// under the wallet's `ON DELETE CASCADE` — and the storage layer's
/// `cascade_meta_on_identity_delete` trigger takes the DET record with it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn removing_a_wallet_deletes_no_record_det_reports_as_wallet_less() {
    let (ctx, sender, _tmp) = offline_testnet_context();
    ctx.ensure_wallet_backend(sender)
        .await
        .expect("ensure_wallet_backend should succeed offline");
    let backend = ctx.wallet_backend().expect("backend wired");
    let (seed_hash, wallet_id) =
        register_backend_only_test_wallet(&backend, crate::test_support::keys::seed()).await;

    // A genuinely wallet-less node — the durability this reconcile mirror
    // exists for, and what keeps this assertion from passing vacuously.
    let node = masternode_qualified_identity();
    let node_id = identity_id_of(&node);
    ctx.insert_local_qualified_identity(&node, &None)
        .expect("insert masternode identity");

    // The downgrade attempt: wallet-owned upstream, then re-stored with no
    // wallet info — e.g. a reload while its wallet is not loaded.
    let owned = wallet_owned_qualified_identity(Some(0));
    ctx.insert_local_qualified_identity(&owned, &Some((seed_hash, 0)))
        .expect("insert wallet-owned identity");
    backend
        .ensure_identity_managed(&seed_hash, &owned.identity, 0)
        .await
        .expect("register with the upstream wallet manager");
    ctx.insert_local_qualified_identity(&owned, &None)
        .expect("re-insert with no wallet info");

    let wallet_less = ctx
        .local_wallet_less_identity_ids()
        .expect("scan wallet-less identity ids");
    assert!(
        wallet_less.contains(&node_id),
        "precondition: the node is one of DET's wallet-less identities"
    );

    backend
        .remove_upstream_wallet(&wallet_id)
        .await
        .expect("remove upstream wallet");

    for id in &wallet_less {
        assert!(
            ctx.get_local_qualified_identity(id)
                .expect("read sidecar")
                .is_some(),
            "removing a wallet must not delete a record DET reports as wallet-less"
        );
    }

    backend.shutdown().await;
}

/// The node's DET record and its unowned registration both outlive the removal
/// of every wallet: an unowned row has no live `wallets` foreign key, so no
/// wallet's `ON DELETE CASCADE` reaches it and the storage layer's
/// `cascade_meta_on_identity_delete` trigger never fires for it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unowned_registration_survives_removal_of_every_wallet() {
    let (ctx, sender, _tmp) = offline_testnet_context();
    ctx.ensure_wallet_backend(sender)
        .await
        .expect("ensure_wallet_backend should succeed offline");
    let backend = ctx.wallet_backend().expect("backend wired");
    let (_, wallet_a) =
        register_backend_only_test_wallet(&backend, crate::test_support::keys::seed()).await;
    let (_, wallet_b) =
        register_backend_only_test_wallet(&backend, crate::test_support::keys::seed()).await;

    let node = masternode_qualified_identity();
    let node_id = identity_id_of(&node);
    ctx.insert_local_qualified_identity(&node, &None)
        .expect("insert masternode identity");

    for wallet_id in [wallet_a, wallet_b] {
        backend
            .remove_upstream_wallet(&wallet_id)
            .await
            .expect("remove upstream wallet");
    }

    assert!(
        ctx.get_local_qualified_identity(&node_id)
            .expect("read sidecar")
            .is_some(),
        "the node's DET record must survive removal of every wallet"
    );
    assert!(
        backend
            .unowned_identity_ids()
            .expect("read unowned identities")
            .contains(&node_id),
        "the unowned registration must survive removal of every wallet"
    );

    backend.shutdown().await;
}

/// Deleting a node in DET withdraws it from the unowned scope, so the wallet
/// store does not keep advertising a node this device no longer has.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn deleting_a_wallet_less_identity_withdraws_its_unowned_registration() {
    let (ctx, sender, _tmp) = offline_testnet_context();
    ctx.ensure_wallet_backend(sender)
        .await
        .expect("ensure_wallet_backend should succeed offline");
    let backend = ctx.wallet_backend().expect("backend wired");

    let node = masternode_qualified_identity();
    let node_id = identity_id_of(&node);
    ctx.insert_local_qualified_identity(&node, &None)
        .expect("insert masternode identity");
    assert!(
        backend
            .unowned_identity_ids()
            .expect("read unowned identities")
            .contains(&node_id),
        "precondition: the node is registered unowned"
    );

    ctx.delete_local_qualified_identity(&node_id)
        .expect("delete masternode identity");

    assert!(
        !backend
            .unowned_identity_ids()
            .expect("read unowned identities")
            .contains(&node_id),
        "a deleted node must not stay registered in the unowned scope"
    );

    backend.shutdown().await;
}

/// The reconcile's removal half closes the gap a lost tombstone leaves: an
/// upstream registration whose sidecar record is genuinely gone — simulating
/// a crash between the sidecar delete and its upstream tombstone — is
/// withdrawn on the next reconcile pass rather than advertised forever.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reconcile_withdraws_a_stale_registration_the_sidecar_no_longer_has() {
    let (ctx, sender, _tmp) = offline_testnet_context();
    ctx.ensure_wallet_backend(sender)
        .await
        .expect("ensure_wallet_backend should succeed offline");
    let backend = ctx.wallet_backend().expect("backend wired");

    let node = masternode_qualified_identity();
    let node_id = identity_id_of(&node);
    ctx.insert_local_qualified_identity(&node, &None)
        .expect("insert masternode identity");
    assert!(
        backend
            .unowned_identity_ids()
            .expect("read unowned identities")
            .contains(&node_id),
        "precondition: the node is registered unowned"
    );

    // Drop the sidecar record directly, bypassing `delete_local_qualified_identity`
    // (which would also withdraw the registration synchronously) — the drift
    // this reconcile pass exists to repair.
    ctx.remove_local_qualified_identity_from_index_only(&node_id)
        .expect("drop sidecar record");
    assert!(
        backend
            .unowned_identity_ids()
            .expect("read unowned identities")
            .contains(&node_id),
        "precondition: the stale registration survives the sidecar-only removal"
    );

    ctx.reconcile_unowned_identities(&backend);

    assert!(
        !backend
            .unowned_identity_ids()
            .expect("read unowned identities")
            .contains(&node_id),
        "the reconcile must withdraw a registration its sidecar no longer has"
    );

    backend.shutdown().await;
}

/// The reconcile's two id snapshots are not a consistent pair: an identity
/// stored between them is already registered upstream while still absent from
/// the sidecar scan, which reads as a stale registration. Withdrawing it would
/// tombstone a live record, so the removal loop re-checks each candidate
/// against the sidecar as it stands now.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reconcile_does_not_withdraw_an_identity_inserted_between_its_two_snapshots() {
    let (ctx, sender, _tmp) = offline_testnet_context();
    ctx.ensure_wallet_backend(sender)
        .await
        .expect("ensure_wallet_backend should succeed offline");
    let backend = ctx.wallet_backend().expect("backend wired");

    let latecomer = masternode_qualified_identity();
    let latecomer_id = identity_id_of(&latecomer);

    ctx.reconcile_unowned_identities_seamed(&backend, || {
        ctx.insert_local_qualified_identity(&latecomer, &None)
            .expect("insert during the reconcile's snapshot window");
    });

    assert!(
        backend
            .unowned_identity_ids()
            .expect("read unowned identities")
            .contains(&latecomer_id),
        "an identity stored during the reconcile must keep its registration"
    );
    assert!(
        ctx.get_local_qualified_identity(&latecomer_id)
            .expect("read sidecar")
            .is_some(),
        "precondition: the racing insert really did store the identity"
    );

    backend.shutdown().await;
}

/// Ownership changes preserve identity metadata until the wallet's ordinary
/// reconciliation durably promotes the unowned parent row.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reconcile_preserves_wallet_owned_identity_until_durable_promotion() {
    use crate::wallet_backend::DetScope;

    let (ctx, sender, tmp) = offline_testnet_context();
    ctx.ensure_wallet_backend(sender)
        .await
        .expect("ensure_wallet_backend should succeed offline");
    let backend = ctx.wallet_backend().expect("backend wired");
    let (seed_hash, wallet_id) =
        register_backend_only_test_wallet(&backend, crate::test_support::keys::seed()).await;

    // Registered unowned by an earlier boot, then stored as wallet-owned: the
    // registration is stale from that moment on.
    let owned = wallet_owned_qualified_identity(Some(0));
    let owned_id = identity_id_of(&owned);
    backend
        .ensure_identity_unowned(&owned.identity)
        .expect("register unowned");
    ctx.insert_local_qualified_identity(&owned, &Some((seed_hash, 0)))
        .expect("insert wallet-owned identity");
    let id_bytes = owned_id.to_buffer();
    backend
        .kv()
        .put(
            DetScope::Identity(&id_bytes),
            "test:identity-note",
            &"keep this note",
        )
        .expect("store identity metadata");

    ctx.reconcile_unowned_identities(&backend);

    assert_eq!(
        ctx.stored_identity_wallet_link(&owned_id)
            .expect("read identity ownership after reconciliation"),
        Some((seed_hash, 0)),
        "reconciling the unowned mirror must preserve the live identity sidecar"
    );
    assert!(
        backend
            .unowned_identity_ids()
            .expect("read unowned identities before promotion")
            .contains(&owned_id),
        "the parent row must remain until wallet reconciliation promotes it"
    );

    ctx.reconcile_managed_identities(&backend, &seed_hash).await;
    ctx.reconcile_unowned_identities(&backend);

    assert!(
        !backend
            .unowned_identity_ids()
            .expect("read unowned identities")
            .contains(&owned_id),
        "durable promotion must remove the identity from the unowned scope"
    );
    let conn = rusqlite::Connection::open_with_flags(
        wallet_database_path(tmp.path(), Network::Testnet),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .expect("open persisted identity store");
    let persisted_owner: (Vec<u8>, u32) = conn
        .query_row(
            "SELECT wallet_id, identity_index FROM identities WHERE identity_id = ?1",
            [&id_bytes[..]],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("read promoted identity ownership");
    assert_eq!(persisted_owner, (wallet_id.to_vec(), 0));
    assert_eq!(
        ctx.stored_identity_wallet_link(&owned_id)
            .expect("read identity ownership after promotion"),
        Some((seed_hash, 0))
    );
    assert_eq!(
        backend
            .kv()
            .get::<String>(DetScope::Identity(&id_bytes), "test:identity-note")
            .expect("read identity metadata after promotion"),
        Some("keep this note".to_owned())
    );

    backend.shutdown().await;
}

/// An unavailable owning wallet defers promotion without deleting the identity.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reconcile_preserves_wallet_owned_identity_when_promotion_is_unavailable() {
    let (ctx, sender, _tmp) = offline_testnet_context();
    ctx.ensure_wallet_backend(sender)
        .await
        .expect("ensure wallet backend");
    let backend = ctx.wallet_backend().expect("backend wired");
    let seed_hash = [0x59; 32];
    let owned = wallet_owned_qualified_identity(Some(0));
    let owned_id = identity_id_of(&owned);
    backend
        .ensure_identity_unowned(&owned.identity)
        .expect("register unowned");
    ctx.insert_local_qualified_identity(&owned, &Some((seed_hash, 0)))
        .expect("store identity whose wallet is unavailable");
    assert!(backend.registered_wallet_id(&seed_hash).is_none());

    for _ in 0..2 {
        ctx.reconcile_unowned_identities(&backend);
        ctx.reconcile_managed_identities(&backend, &seed_hash).await;
        assert_eq!(
            ctx.stored_identity_wallet_link(&owned_id)
                .expect("read retained identity ownership"),
            Some((seed_hash, 0))
        );
        assert!(
            backend
                .unowned_identity_ids()
                .expect("read retained parent row")
                .contains(&owned_id)
        );
    }

    backend.shutdown().await;
}

/// The registration direction has the withdrawal direction's race in mirror
/// image: an identity that is wallet-less in the id scan and gains a wallet
/// before the loop reaches it must not be registered unowned. Upstream's row
/// is absent either way — an insert with a wallet hint writes none — so only
/// the sidecar can answer, and only if it is re-read.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reconcile_does_not_register_an_identity_that_gained_a_wallet_after_the_snapshot() {
    let (ctx, sender, _tmp) = offline_testnet_context();
    ctx.ensure_wallet_backend(sender)
        .await
        .expect("ensure_wallet_backend should succeed offline");
    let backend = ctx.wallet_backend().expect("backend wired");
    let (seed_hash, _) =
        register_backend_only_test_wallet(&backend, crate::test_support::keys::seed()).await;

    // Wallet-less in the id scan and absent from the unowned scope, i.e. a
    // registration candidate the moment the reconcile takes its snapshot.
    let identity = wallet_owned_qualified_identity(Some(0));
    let identity_id = identity_id_of(&identity);
    ctx.insert_local_qualified_identity_sidecar_only(&identity)
        .expect("insert sidecar-only");

    ctx.reconcile_unowned_identities_seamed(&backend, || {
        ctx.insert_local_qualified_identity(&identity, &Some((seed_hash, 0)))
            .expect("identity gains a wallet during the reconcile's snapshot window");
    });

    assert!(
        !backend
            .unowned_identity_ids()
            .expect("read unowned identities")
            .contains(&identity_id),
        "an identity that gained a wallet must not be registered unowned"
    );

    backend.shutdown().await;
}

/// An unverified mirror must never cost an identity the wallet link it
/// already had. A wallet-store read that failed proves nothing about where
/// upstream files the row, so it cannot license the one write that is
/// destructive: upstream keeps the row under its wallet either way, and a
/// sidecar recording `wallet_hash: None` anyway sits under that wallet's
/// `ON DELETE CASCADE` while claiming to be out of its reach.
///
/// Registering the identity with the upstream wallet manager is what gives
/// the assertion teeth — without it upstream holds no row at all, nothing
/// cascades, and the test passes whatever the code does.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_mirror_read_failure_keeps_the_wallet_link_of_a_wallet_owned_row() {
    let (ctx, sender, _tmp) = offline_testnet_context();
    ctx.ensure_wallet_backend(sender)
        .await
        .expect("ensure_wallet_backend should succeed offline");
    let backend = ctx.wallet_backend().expect("backend wired");
    let (seed_hash, _) =
        register_backend_only_test_wallet(&backend, crate::test_support::keys::seed()).await;

    let owned = wallet_owned_qualified_identity(Some(0));
    let owned_id = identity_id_of(&owned);
    ctx.insert_local_qualified_identity(&owned, &Some((seed_hash, 0)))
        .expect("insert wallet-owned identity");
    backend
        .ensure_identity_managed(&seed_hash, &owned.identity, 0)
        .await
        .expect("register with the upstream wallet manager");

    backend.set_unowned_read_test_failure(true);
    ctx.insert_local_qualified_identity(&owned, &None)
        .expect("re-insert with no wallet info");
    backend.set_unowned_read_test_failure(false);

    assert_eq!(
        ctx.stored_identity_wallet_link(&owned_id)
            .expect("read the sidecar wallet link"),
        Some((seed_hash, 0)),
        "a wallet link may only be given up against a mirror that was verified; \
         a failed wallet-store read verifies nothing"
    );

    backend.shutdown().await;
}

/// A save no requester reports for tells the GUI user that the record kept
/// its wallet link, in the wallet store's own words.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_kept_wallet_link_warns_the_user() {
    let (ctx, sender, _tmp) = offline_testnet_context();
    ctx.ensure_wallet_backend(sender)
        .await
        .expect("ensure_wallet_backend should succeed offline");
    let backend = ctx.wallet_backend().expect("backend wired");
    let (seed_hash, _) =
        register_backend_only_test_wallet(&backend, crate::test_support::keys::seed()).await;
    let owned = wallet_owned_qualified_identity(Some(0));
    ctx.insert_local_qualified_identity(&owned, &Some((seed_hash, 0)))
        .expect("insert wallet-owned identity");

    backend.set_unowned_read_test_failure(true);
    ctx.insert_local_qualified_identity(&owned, &None)
        .expect("re-insert with no wallet info");
    backend.set_unowned_read_test_failure(false);

    let banner_texts = crate::ui::components::message_banner::global_banner_texts(ctx.egui_ctx());
    assert_eq!(
        banner_texts,
        vec![TaskError::WalletStorageNotReady.to_string()],
        "the banner says why, in the wallet store's own words"
    );

    backend.shutdown().await;
}

/// A kept link is reported only once the record is written: a save that then
/// fails keeps no link worth reporting, so the user sees only its error.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_kept_wallet_link_whose_write_fails_raises_no_warning() {
    let (ctx, sender, _tmp) = offline_testnet_context();
    ctx.ensure_wallet_backend(sender)
        .await
        .expect("ensure_wallet_backend should succeed offline");
    let backend = ctx.wallet_backend().expect("backend wired");
    let (seed_hash, _) =
        register_backend_only_test_wallet(&backend, crate::test_support::keys::seed()).await;
    let owned = wallet_owned_qualified_identity(Some(0));
    ctx.insert_local_qualified_identity(&owned, &Some((seed_hash, 0)))
        .expect("insert wallet-owned identity");
    // Fail the record write, which runs after the mirror check.
    let store = ctx.det_kv().expect("kv handle").failing_store();
    store.fail_next_puts_containing("det:identity:v1", 1);
    ctx.set_det_kv_override_for_test(crate::wallet_backend::DetKv::from_store(store));

    backend.set_unowned_read_test_failure(true);
    let outcome = ctx.insert_local_qualified_identity(&owned, &None);
    backend.set_unowned_read_test_failure(false);

    assert!(
        outcome.is_err(),
        "precondition: the write must fail, got {outcome:?}"
    );
    let banner_texts = crate::ui::components::message_banner::global_banner_texts(ctx.egui_ctx());
    assert!(banner_texts.is_empty(), "{banner_texts:?}");

    backend.shutdown().await;
}

/// The same unverified mirror, with no earlier wallet link to fall back on:
/// there is nothing to keep, so the mutation is refused outright rather than
/// committing the wallet-less claim upstream contradicts. Nothing is
/// persisted — no record, no enumeration-index entry — so wallet removal has
/// nothing of this identity's to take, which is why this case needs no
/// removal test of its own.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_mirror_read_failure_with_no_sidecar_link_refuses_the_insert() {
    let (ctx, sender, _tmp) = offline_testnet_context();
    ctx.ensure_wallet_backend(sender)
        .await
        .expect("ensure_wallet_backend should succeed offline");
    let backend = ctx.wallet_backend().expect("backend wired");
    let (seed_hash, _) =
        register_backend_only_test_wallet(&backend, crate::test_support::keys::seed()).await;

    // Upstream owns the row; DET has never heard of the identity.
    let owned = wallet_owned_qualified_identity(Some(0));
    let owned_id = identity_id_of(&owned);
    backend
        .ensure_identity_managed(&seed_hash, &owned.identity, 0)
        .await
        .expect("register with the upstream wallet manager");

    backend.set_unowned_read_test_failure(true);
    let outcome = ctx.insert_local_qualified_identity(&owned, &None);
    backend.set_unowned_read_test_failure(false);

    assert!(
        matches!(outcome, Err(TaskError::WalletStorageNotReady)),
        "an unverifiable mirror with nothing to fall back on must refuse the insert, \
         got {outcome:?}"
    );
    assert!(
        ctx.get_local_qualified_identity(&owned_id)
            .expect("read sidecar")
            .is_none(),
        "a refused insert must leave no record behind"
    );
    assert!(
        !ctx.local_wallet_less_identity_ids()
            .expect("scan wallet-less identity ids")
            .contains(&owned_id),
        "a refused insert must leave no enumeration-index entry behind"
    );

    backend.shutdown().await;
}

/// The first-insert flavour of the same hazard: upstream already files the
/// row under a wallet, so its out-of-wallet upsert skips the mirror write and
/// the readback reports it missing. With no earlier sidecar record, DET has
/// no wallet link to keep and no evidence for the wallet-less claim either —
/// the insert is refused rather than guessed at.
///
/// This case needs no wallet-removal counterpart of its own: the assertions
/// below leave nothing for a removal to reach, neither a record nor an
/// enumeration-index entry.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_wallet_owned_upstream_row_with_no_sidecar_refuses_the_wallet_less_insert() {
    let (ctx, sender, _tmp) = offline_testnet_context();
    ctx.ensure_wallet_backend(sender)
        .await
        .expect("ensure_wallet_backend should succeed offline");
    let backend = ctx.wallet_backend().expect("backend wired");
    let (seed_hash, _) =
        register_backend_only_test_wallet(&backend, crate::test_support::keys::seed()).await;

    let owned = wallet_owned_qualified_identity(Some(0));
    let owned_id = identity_id_of(&owned);
    backend
        .ensure_identity_managed(&seed_hash, &owned.identity, 0)
        .await
        .expect("register with the upstream wallet manager");

    let outcome = ctx.insert_local_qualified_identity(&owned, &None);

    assert!(
        matches!(
            outcome,
            Err(TaskError::UnownedIdentityMirrorMissing { identity_id }) if identity_id == owned_id
        ),
        "a wallet-less insert upstream refuses to mirror must fail with the refusal's \
         own typed error, got {outcome:?}"
    );
    assert!(
        ctx.get_local_qualified_identity(&owned_id)
            .expect("read sidecar")
            .is_none(),
        "a refused insert must leave no record behind"
    );
    assert!(
        !ctx.local_wallet_less_identity_ids()
            .expect("scan wallet-less identity ids")
            .contains(&owned_id),
        "a refused insert must leave no enumeration-index entry behind"
    );

    backend.shutdown().await;
}

/// What DET reports as wallet-less is exactly what removing a wallet may not
/// reach, and a mirror read failure over a wallet-owned row is how the two
/// come apart: flip that record to `wallet_hash: None` and it joins the
/// wallet-less set while its upstream row stays under the wallet's `ON DELETE
/// CASCADE`, so removing that wallet fires `cascade_meta_on_identity_delete`
/// and takes the DET record DET just swore was safe.
///
/// The kept link is what closes that gap, so that is where this test fails
/// without it — at the membership assertion, before the removal runs. Past
/// that point the removal shows the other half of the contract: it takes the
/// record still linked to the wallet, and none of the wallet-less ones.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn removing_a_wallet_deletes_no_wallet_less_record_after_a_mirror_read_failure() {
    let (ctx, sender, _tmp) = offline_testnet_context();
    ctx.ensure_wallet_backend(sender)
        .await
        .expect("ensure_wallet_backend should succeed offline");
    let backend = ctx.wallet_backend().expect("backend wired");
    let (seed_hash, wallet_id) =
        register_backend_only_test_wallet(&backend, crate::test_support::keys::seed()).await;

    // A genuinely wallet-less node, so the surviving-records assertion has
    // something to range over instead of passing vacuously.
    let node = masternode_qualified_identity();
    let node_id = identity_id_of(&node);
    ctx.insert_local_qualified_identity(&node, &None)
        .expect("insert masternode identity");

    let owned = wallet_owned_qualified_identity(Some(0));
    let owned_id = identity_id_of(&owned);
    ctx.insert_local_qualified_identity(&owned, &Some((seed_hash, 0)))
        .expect("insert wallet-owned identity");
    backend
        .ensure_identity_managed(&seed_hash, &owned.identity, 0)
        .await
        .expect("register with the upstream wallet manager");

    backend.set_unowned_read_test_failure(true);
    ctx.insert_local_qualified_identity(&owned, &None)
        .expect("re-insert with no wallet info");
    backend.set_unowned_read_test_failure(false);

    let wallet_less = ctx
        .local_wallet_less_identity_ids()
        .expect("scan wallet-less identity ids");
    assert!(
        wallet_less.contains(&node_id),
        "precondition: the node is one of DET's wallet-less identities"
    );
    assert!(
        !wallet_less.contains(&owned_id),
        "an unverifiable downgrade must leave the identity out of the wallet-less set, \
         because that is the set removing a wallet may not reach"
    );

    backend
        .remove_upstream_wallet(&wallet_id)
        .await
        .expect("remove upstream wallet");

    for id in &wallet_less {
        assert!(
            ctx.get_local_qualified_identity(id)
                .expect("read sidecar")
                .is_some(),
            "removing a wallet must not delete a record DET reports as wallet-less"
        );
    }
    // The cascade really did fire, so the assertion above is about a removal
    // that reached DET's records rather than one that did nothing. A record
    // DET reports as wallet-OWNED going with its wallet is the intended
    // semantics, not collateral damage.
    assert!(
        ctx.get_local_qualified_identity(&owned_id)
            .expect("read sidecar")
            .is_none(),
        "a record still linked to the removed wallet must go with it"
    );

    backend.shutdown().await;
}

/// A record that is *already* wallet-less has nothing left to protect: the
/// wallet-free claim it carries is the one this write would restate, so an
/// unverifiable mirror is no reason to reject it. Refusing would forfeit
/// whatever else the write carried — the alias here, and on
/// `IdentityTask::LoadIdentity` a whole refreshed identity — to repair a
/// divergence that declining to rewrite the record does not repair.
///
/// Masternodes and evonodes are wallet-less by design and take this path on
/// every refresh, so this is the common case, not an edge.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_mirror_read_failure_still_accepts_a_record_already_stored_wallet_less() {
    let (ctx, sender, _tmp) = offline_testnet_context();
    ctx.ensure_wallet_backend(sender)
        .await
        .expect("ensure_wallet_backend should succeed offline");
    let backend = ctx.wallet_backend().expect("backend wired");

    let mut node = masternode_qualified_identity();
    let node_id = identity_id_of(&node);
    ctx.insert_local_qualified_identity(&node, &None)
        .expect("first insert: the mirror lands and the record is wallet-less");

    // The refresh every masternode/evonode reload performs.
    node.alias = Some("hp-masternode-1-renamed".to_string());

    backend.set_unowned_read_test_failure(true);
    let outcome = ctx.insert_local_qualified_identity(&node, &None);
    backend.set_unowned_read_test_failure(false);

    assert!(
        outcome.is_ok(),
        "a record already stored wallet-less must still accept a write that leaves it \
         wallet-less, got {outcome:?}"
    );
    assert_eq!(
        ctx.get_local_qualified_identity(&node_id)
            .expect("read sidecar")
            .expect("the record is still stored")
            .alias,
        Some("hp-masternode-1-renamed".to_string()),
        "the accepted write must actually land, not merely return Ok"
    );
    assert_eq!(
        ctx.stored_identity_wallet_link(&node_id)
            .expect("read the sidecar wallet link"),
        None,
        "the record must stay wallet-less: this write changes nothing about its scope"
    );

    backend.shutdown().await;
}

/// A rewrite of an already-wallet-less record proceeds even when the mirror
/// cannot be confirmed, so the divergence it leaves behind — DET calling the
/// identity wallet-free while the wallet store will not say so — is invisible
/// unless this path says it out loud. It tells the user, for the same reason
/// the kept-link path does: no boot revisits an accepted write, and a banner
/// alone logs nothing headless (MCP/CLI), where no frame ever renders it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_wallet_less_rewrite_the_mirror_cannot_confirm_warns_the_user() {
    let (ctx, sender, _tmp) = offline_testnet_context();
    ctx.ensure_wallet_backend(sender)
        .await
        .expect("ensure_wallet_backend should succeed offline");
    let backend = ctx.wallet_backend().expect("backend wired");

    let mut node = masternode_qualified_identity();
    ctx.insert_local_qualified_identity(&node, &None)
        .expect("first insert: the mirror lands and the record is wallet-less");
    node.alias = Some("hp-masternode-1-renamed".to_string());

    backend.set_unowned_read_test_failure(true);
    ctx.insert_local_qualified_identity(&node, &None)
        .expect("a record already stored wallet-less still accepts the write");
    backend.set_unowned_read_test_failure(false);

    // The banner has to describe *this* outcome: the record landed and only its
    // confirmation is missing. The kept-link arm's text — the mirror error's
    // own, reporting a write that did not happen — would be a lie here.
    let banner_texts = crate::ui::components::message_banner::global_banner_texts(ctx.egui_ctx());
    assert!(
        banner_texts.contains(&unconfirmed_wallet_free_banner_text()),
        "a wallet-free rewrite the wallet store could not confirm must warn the user, \
         got {banner_texts:?}"
    );

    backend.shutdown().await;
}

/// The one banner text the wallet-less arm raises. Named once here because
/// three tests assert on it and the point of the wording is that it is
/// identical for every identity — an id in it would defeat the tray's dedup.
fn unconfirmed_wallet_free_banner_text() -> String {
    "An identity was saved, but this device's wallet data does not yet confirm that it belongs \
     to no wallet. Restart the application to complete the update."
        .to_string()
}

/// The banner reports a saved record, so it may not be raised until the record
/// is saved. Every write of the insert — the vault encode, the enumeration
/// index, the blob — runs after the mirror check that raises it, and any of
/// them can fail the insert outright.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_wallet_less_rewrite_that_fails_to_save_claims_no_save() {
    let (ctx, sender, _tmp) = offline_testnet_context();
    ctx.ensure_wallet_backend(sender)
        .await
        .expect("ensure_wallet_backend should succeed offline");
    let backend = ctx.wallet_backend().expect("backend wired");

    let mut node = masternode_qualified_identity();
    let node_id = identity_id_of(&node);
    ctx.insert_local_qualified_identity(&node, &None)
        .expect("first insert: the mirror lands and the record is wallet-less");

    // Break a write that runs after the mirror check: the Global enumeration
    // index no longer decodes, so `index_add_identity` fails and the insert
    // returns having persisted nothing.
    ctx.det_kv()
        .expect("kv handle")
        .put(
            crate::wallet_backend::DetScope::Global,
            "det:identity_index:v1",
            &"not an id roster".to_string(),
        )
        .expect("corrupt the enumeration index");

    node.alias = Some("renamed-by-the-user".to_string());
    backend.set_unowned_read_test_failure(true);
    let outcome = ctx.insert_local_qualified_identity(&node, &None);
    backend.set_unowned_read_test_failure(false);

    assert!(
        outcome.is_err(),
        "precondition: the write after the mirror check must fail, got {outcome:?}"
    );
    assert_ne!(
        ctx.get_local_qualified_identity(&node_id)
            .expect("read the record back")
            .and_then(|qi| qi.alias)
            .as_deref(),
        Some("renamed-by-the-user"),
        "precondition: the edit must not have been persisted"
    );

    // Any claim of a save, not merely the current wording of one: a banner that
    // says "saved" here is wrong however it is phrased.
    let banner_texts = crate::ui::components::message_banner::global_banner_texts(ctx.egui_ctx());
    assert!(
        !banner_texts.iter().any(|t| t.contains("was saved")),
        "no banner may report a saved identity when the insert failed, got {banner_texts:?}"
    );

    backend.shutdown().await;
}

/// The tray holds five messages and this banner never auto-dismisses, so the
/// warning must be one message however many identities hit it. A masternode
/// operator refreshing six wallet-less nodes under a single mirror failure is
/// an ordinary shape, and it may not cost the user the message they were
/// reading. Dedup is by exact text — hence no identity id in it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn wallet_less_rewrites_warn_once_rather_than_flooding_the_banner_tray() {
    let (ctx, sender, _tmp) = offline_testnet_context();
    ctx.ensure_wallet_backend(sender)
        .await
        .expect("ensure_wallet_backend should succeed offline");
    let backend = ctx.wallet_backend().expect("backend wired");

    let nodes: Vec<_> = (0..6).map(|_| masternode_qualified_identity()).collect();
    for node in &nodes {
        ctx.insert_local_qualified_identity(node, &None)
            .expect("seed a wallet-less node");
    }
    crate::ui::components::MessageBanner::set_global(
        ctx.egui_ctx(),
        "Your withdrawal was submitted.",
        crate::ui::MessageType::Success,
    );

    backend.set_unowned_read_test_failure(true);
    for node in &nodes {
        ctx.insert_local_qualified_identity(node, &None)
            .expect("a record already stored wallet-less still accepts the write");
    }
    backend.set_unowned_read_test_failure(false);

    let banner_texts = crate::ui::components::message_banner::global_banner_texts(ctx.egui_ctx());
    assert_eq!(
        banner_texts
            .iter()
            .filter(|t| *t == &unconfirmed_wallet_free_banner_text())
            .count(),
        1,
        "six identities in one condition must warn once, got {banner_texts:?}"
    );
    assert!(
        banner_texts
            .iter()
            .any(|t| t.contains("withdrawal was submitted")),
        "a routine wallet-less refresh must not evict the message the user was reading, \
         got {banner_texts:?}"
    );

    backend.shutdown().await;
}

/// Upstream's `remove_identity` persists its tombstone through
/// `persist_removal`, which logs a persister failure and returns anyway
/// (`manager/lifecycle.rs` at pin `4784de03`), so a removal that never reached
/// disk arrives here as `Ok`. Reporting that as a deletion would be a lie the
/// caller acts on: `delete_local_qualified_identity` logs nothing, and the boot
/// reconcile counts the withdrawal it did not make.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_swallowed_unowned_removal_is_reported_not_claimed_successful() {
    let (ctx, sender, _tmp) = offline_testnet_context();
    ctx.ensure_wallet_backend(sender)
        .await
        .expect("ensure_wallet_backend should succeed offline");
    let backend = ctx.wallet_backend().expect("backend wired");

    let node = masternode_qualified_identity();
    let node_id = identity_id_of(&node);
    ctx.insert_local_qualified_identity(&node, &None)
        .expect("insert masternode identity");
    assert!(
        backend
            .unowned_identity_ids()
            .expect("read unowned identities")
            .contains(&node_id),
        "precondition: the node is registered unowned"
    );

    backend.set_swallow_next_unowned_removal();
    let outcome = backend.remove_unowned_identity(&node_id);

    assert!(
        matches!(
            outcome,
            Err(TaskError::UnownedIdentityMirrorRemains { identity_id }) if identity_id == node_id
        ),
        "a removal whose tombstone never landed must say so, got {outcome:?}"
    );
    // The error has to be true, not merely returned: the row it names is the
    // one still on disk.
    assert!(
        backend
            .unowned_identity_ids()
            .expect("read unowned identities")
            .contains(&node_id),
        "the reported failure must describe the actual state — the row is still registered"
    );

    backend.shutdown().await;
}

/// A refused insert must strand nothing in the vault either. The mirror check
/// runs before `encode_identity_blob_vault_first` precisely so a refusal
/// leaves no `InVault` secret behind for a record that was never written —
/// an orphan no later read reaches and no delete path knows to reap.
///
/// The identity needs a resident plaintext key for this to mean anything: the
/// vault write is skipped outright for a key-less one, which is every other
/// fixture here.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refused_insert_strands_no_vault_entry() {
    use crate::model::qualified_identity::PrivateKeyTarget;
    use crate::model::qualified_identity::encrypted_key_storage::{KeyStorage, PrivateKeyData};
    use crate::model::qualified_identity::qualified_identity_public_key::QualifiedIdentityPublicKey;
    use crate::wallet_backend::IdentityKeyView;
    use dash_sdk::dpp::identity::identity_public_key::accessors::v0::IdentityPublicKeyGettersV0;
    use dash_sdk::dpp::version::PlatformVersion;
    use dash_sdk::platform::IdentityPublicKey;

    let (ctx, sender, _tmp) = offline_testnet_context();
    ctx.ensure_wallet_backend(sender)
        .await
        .expect("ensure_wallet_backend should succeed offline");
    let backend = ctx.wallet_backend().expect("backend wired");
    let (seed_hash, _) =
        register_backend_only_test_wallet(&backend, crate::test_support::keys::seed()).await;

    let mut owned = wallet_owned_qualified_identity(Some(0));
    let public_key = IdentityPublicKey::random_key(1, Some(1), PlatformVersion::latest());
    let key_id = public_key.id();
    let mut keys = KeyStorage::default();
    keys.insert_at(
        (PrivateKeyTarget::PrivateKeyOnMainIdentity, key_id),
        (
            QualifiedIdentityPublicKey::from(public_key),
            PrivateKeyData::Clear(crate::test_support::keys::secret_bytes()),
        ),
    );
    owned.private_keys = keys;
    let owned_id = identity_id_of(&owned);

    // Upstream owns the row and DET has no record, so the insert is refused.
    backend
        .ensure_identity_managed(&seed_hash, &owned.identity, 0)
        .await
        .expect("register with the upstream wallet manager");

    let outcome = ctx.insert_local_qualified_identity(&owned, &None);
    assert!(
        outcome.is_err(),
        "precondition: the insert is refused, got {outcome:?}"
    );

    let vaulted = IdentityKeyView::new(backend.secret_store(), owned_id.to_buffer())
        .get(&PrivateKeyTarget::PrivateKeyOnMainIdentity, key_id)
        .expect("vault read");
    assert!(
        vaulted.is_none(),
        "a refused insert must strand no vault entry; found one for key {key_id}"
    );

    backend.shutdown().await;
}

/// The refusal to record a wallet-less identity reaches the user. Storing an
/// identity is a user action whose outcome differs from what was asked for,
/// and the identity keeps a wallet link whose removal takes the record with
/// it — a silent `debug!` line is not a signal anyone receives.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unverifiable_wallet_less_downgrade_warns_the_user() {
    let (ctx, sender, _tmp) = offline_testnet_context();
    ctx.ensure_wallet_backend(sender)
        .await
        .expect("ensure_wallet_backend should succeed offline");
    let backend = ctx.wallet_backend().expect("backend wired");
    let (seed_hash, _) =
        register_backend_only_test_wallet(&backend, crate::test_support::keys::seed()).await;

    let owned = wallet_owned_qualified_identity(Some(0));
    let owned_id = identity_id_of(&owned);
    ctx.insert_local_qualified_identity(&owned, &Some((seed_hash, 0)))
        .expect("insert wallet-owned identity");
    backend
        .ensure_identity_managed(&seed_hash, &owned.identity, 0)
        .await
        .expect("register with the upstream wallet manager");
    crate::ui::components::MessageBanner::clear_all_global(ctx.egui_ctx());

    ctx.insert_local_qualified_identity(&owned, &None)
        .expect("re-insert with no wallet info");

    // The refusal's own typed message, naming the identity — asserting merely
    // that *some* banner exists would survive being told the opposite.
    let banner_texts = crate::ui::components::message_banner::global_banner_texts(ctx.egui_ctx());
    assert!(
        banner_texts.contains(
            &TaskError::UnownedIdentityMirrorMissing {
                identity_id: owned_id
            }
            .to_string()
        ),
        "an identity kept under a wallet against the caller's request must say so \
         through its own typed message, got {banner_texts:?}"
    );

    backend.shutdown().await;
}

/// A missing mirror is either upstream refusing the row or upstream swallowing
/// its own persist failure (it logs and returns `Ok(())`), and only the second
/// is recoverable. One retry costs an already-failing path a single extra
/// attempt — each rebuilds its manager from a fresh read, so it is a real
/// second attempt — and saves the record from a wallet link no boot revisits.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_swallowed_mirror_write_is_retried_before_the_wallet_link_is_kept() {
    let (ctx, sender, _tmp) = offline_testnet_context();
    ctx.ensure_wallet_backend(sender)
        .await
        .expect("ensure_wallet_backend should succeed offline");
    let backend = ctx.wallet_backend().expect("backend wired");
    let (seed_hash, _) =
        register_backend_only_test_wallet(&backend, crate::test_support::keys::seed()).await;

    let owned = wallet_owned_qualified_identity(Some(0));
    let owned_id = identity_id_of(&owned);
    ctx.insert_local_qualified_identity(&owned, &Some((seed_hash, 0)))
        .expect("insert wallet-owned identity");

    backend.set_swallow_next_unowned_write();
    ctx.insert_local_qualified_identity(&owned, &None)
        .expect("re-insert with no wallet info");

    assert_eq!(
        ctx.stored_identity_wallet_link(&owned_id)
            .expect("read the sidecar wallet link"),
        None,
        "a mirror write lost to a swallowed failure must be retried, not answered by \
         keeping the wallet link for good"
    );
    assert!(
        backend
            .unowned_identity_ids()
            .expect("read unowned identities")
            .contains(&owned_id),
        "the retry must land the mirror the first attempt lost"
    );

    backend.shutdown().await;
}

/// `WalletBackend::ensure_identity_unowned` is idempotent at the storage
/// layer itself, not merely because a caller happens to pre-filter: a second
/// call on an already-registered identity is a real no-op, `Ok(false)`, not
/// a silent re-add.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ensure_identity_unowned_second_call_is_a_real_no_op() {
    let (ctx, sender, _tmp) = offline_testnet_context();
    ctx.ensure_wallet_backend(sender)
        .await
        .expect("ensure_wallet_backend should succeed offline");
    let backend = ctx.wallet_backend().expect("backend wired");

    let node = masternode_qualified_identity();
    assert!(
        backend
            .ensure_identity_unowned(&node.identity)
            .expect("first registration"),
        "the first call must newly register the identity"
    );
    assert!(
        !backend
            .ensure_identity_unowned(&node.identity)
            .expect("second registration"),
        "the second call on the same identity must be a no-op, not a re-add"
    );

    backend.shutdown().await;
}

/// An identity first written via `update_local_qualified_identity` —
/// which preserves whatever wallet association it finds (none, for a
/// record the index never learned about) and performs no upstream
/// write-through itself, unlike `insert_local_qualified_identity` — is
/// still picked up by the next boot reconcile rather than lost.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn identity_first_written_via_update_is_picked_up_by_the_boot_reconcile() {
    let (ctx, sender, _tmp) = offline_testnet_context();
    ctx.ensure_wallet_backend(sender)
        .await
        .expect("ensure_wallet_backend should succeed offline");
    let backend = ctx.wallet_backend().expect("backend wired");

    let node = masternode_qualified_identity();
    let node_id = identity_id_of(&node);
    ctx.update_local_qualified_identity(&node)
        .expect("update with no prior record");

    assert!(
        !backend
            .unowned_identity_ids()
            .expect("read unowned identities")
            .contains(&node_id),
        "precondition: update_local_qualified_identity performs no write-through"
    );

    ctx.reconcile_unowned_identities(&backend);

    assert!(
        backend
            .unowned_identity_ids()
            .expect("read unowned identities")
            .contains(&node_id),
        "the boot reconcile must pick up a record the update path never mirrored"
    );

    backend.shutdown().await;
}

/// Boot backfills a node whose DET record predates the unowned registration —
/// every node already on a device that updates into this version — and
/// re-running the reconcile changes nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reconcile_backfills_wallet_less_identities_and_is_idempotent() {
    let data_dir = tempfile::tempdir().expect("tempdir");
    let node = masternode_qualified_identity();
    let node_id = identity_id_of(&node);

    {
        let (ctx, sender) = offline_testnet_context_at(data_dir.path());
        ctx.ensure_wallet_backend(sender)
            .await
            .expect("ensure_wallet_backend should succeed offline");
        let backend = ctx.wallet_backend().expect("backend wired");
        // The genuine pre-#955 on-disk shape: a sidecar record with no
        // upstream mirror at all — a row that was never added, not one
        // added then withdrawn. Every node already on a device that
        // upgrades into this version looks exactly like this.
        ctx.insert_local_qualified_identity_sidecar_only(&node)
            .expect("insert masternode identity sidecar-only");
        assert!(
            !backend
                .unowned_identity_ids()
                .expect("read unowned identities")
                .contains(&node_id),
            "precondition: the node is stored but unregistered"
        );
        backend.shutdown().await;
        let _ = ctx.subtasks.shutdown_async().await;
    }

    // Next boot, over an identical-bytes copy: the first context's advisory
    // locks can linger in-process (see `copy_dir_recursive`).
    // `ensure_wallet_backend` runs `bootstrap_loaded_wallets`, which reconciles.
    let cold_dir = tempfile::tempdir().expect("cold tempdir");
    copy_dir_recursive(data_dir.path(), cold_dir.path());
    let (ctx, sender) = offline_testnet_context_at(cold_dir.path());
    ctx.ensure_wallet_backend(sender)
        .await
        .expect("ensure_wallet_backend should succeed offline");
    let backend = ctx.wallet_backend().expect("backend wired");

    let after_boot = backend
        .unowned_identity_ids()
        .expect("read unowned identities");
    assert!(
        after_boot.contains(&node_id),
        "boot must backfill a node stored before the registration existed"
    );

    ctx.reconcile_unowned_identities(&backend);
    assert_eq!(
        backend
            .unowned_identity_ids()
            .expect("read unowned identities"),
        after_boot,
        "re-running the reconcile must change nothing"
    );

    backend.shutdown().await;
}

/// The index-less top-up funding account must provision on the live wallet,
/// which is watch-only and has no root private key — the account xpub has to be
/// derived from the held seed instead. Without it, upstream's asset-lock builder
/// has no credit-output source and every top-up of an identity outside this
/// wallet fails.
///
/// The second call proves the account reached BOTH the key-wallet and the
/// managed-info collection: the idempotent early return fires only when both
/// probes see it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unbound_topup_funding_account_provisions_on_the_watch_only_wallet() {
    let (ctx, sender, _tmp) = offline_testnet_context();
    ctx.ensure_wallet_backend(sender)
        .await
        .expect("ensure_wallet_backend should succeed offline");
    let backend = ctx.wallet_backend().expect("backend wired");

    let seed = crate::test_support::keys::seed();
    let (seed_hash, _wallet_arc) = register_test_wallet(&ctx, &backend, seed, "payer").await;

    backend
        .ensure_unbound_topup_funding_account(&seed_hash, &seed)
        .await
        .expect("the index-less top-up account must provision on a watch-only wallet");
    backend
        .ensure_unbound_topup_funding_account(&seed_hash, &seed)
        .await
        .expect("the second call must be a no-op, proving both collections hold the account");

    backend.shutdown().await;
}

/// A committed registration write must not be followed by a second one.
///
/// DET's persister answers `store_commits_inline`, so a successful `store` has
/// already committed. A follow-up `flush` would add no durability and would
/// take the per-wallet buffer *including whatever an unrelated writer parked
/// there*: that stranger's terminal failure would come back as this
/// registration's, evicting an account whose row is already on disk.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_committed_registration_write_is_not_followed_by_a_second_write() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (ctx, sender) = offline_testnet_context_at(dir.path());
    ctx.ensure_wallet_backend(sender)
        .await
        .expect("ensure_wallet_backend should succeed offline");
    let backend = ctx.wallet_backend().expect("backend wired");

    let seed = crate::test_support::keys::seed();
    let (seed_hash, _wallet_arc) = register_test_wallet(&ctx, &backend, seed, "one-write").await;

    assert!(
        backend
            .identity_funding_account(
                &seed_hash,
                dash_sdk::dpp::key_wallet::AccountType::IdentityRegistration,
            )
            .await
            .expect("probe the registration account")
            .is_some(),
        "`key-wallet` must already hold the identity-registration account from \
         a wallet's default set. Without it the call below provisions two \
         accounts, and the `store` count it asserts measures upstream's \
         defaults rather than DET's write shape",
    );

    assert!(
        backend.registration_persist_commits_inline(),
        "DET's persister must report `store` as the commit. A buffering backend \
         would have to flush, and the flush count asserted below would be 1",
    );

    let stores_before = backend.registration_persist_store_calls();
    backend
        .ensure_identity_funding_accounts(&seed_hash, &seed, FAULT_TOPUP_INDEX)
        .await
        .expect("an unfaulted provisioning must succeed");

    assert_eq!(
        backend.registration_persist_store_calls() - stores_before,
        1,
        "the registration must reach disk in exactly one `store`",
    );
    assert_eq!(
        backend.registration_persist_flush_calls(),
        0,
        "a committed `store` must not be followed by a `flush` — it adds no \
         durability, and the shared buffer it would adopt lets an unrelated \
         writer's terminal failure discard this registration",
    );

    let view = backend
        .identity_funding_account(&seed_hash, fault_topup_account_type())
        .await
        .expect("probe the funding account")
        .expect("the provisioned account must be live in memory");
    assert!(view.managed, "both collections must hold the account");
    assert!(
        !backend.registration_persist_buffer_is_staged(),
        "a committed write must leave nothing staged",
    );

    backend.shutdown().await;
    assert_eq!(
        persisted_account_registration_rows(dir.path(), "identity_topup", FAULT_TOPUP_INDEX),
        1,
        "the single `store` must have made the registration durable",
    );
}

/// A transient persister failure must be ridden out, not surfaced.
///
/// The persistence contract says a transient `store` keeps the changeset
/// buffered and a bare `flush` completes it. Rolling the account out of memory
/// instead leaves the staged row able to land later under a live wallet that no
/// longer has the account — a manifest and a wallet that disagree about which
/// accounts exist.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_transient_registration_persist_failure_is_retried_and_keeps_the_account() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (ctx, sender) = offline_testnet_context_at(dir.path());
    ctx.ensure_wallet_backend(sender)
        .await
        .expect("ensure_wallet_backend should succeed offline");
    let backend = ctx.wallet_backend().expect("backend wired");

    let seed = crate::test_support::keys::seed();
    let (seed_hash, _wallet_arc) = register_test_wallet(&ctx, &backend, seed, "transient").await;

    backend.arm_registration_persist_faults([PersistenceErrorKind::Transient]);
    backend
        .ensure_identity_funding_accounts(&seed_hash, &seed, FAULT_TOPUP_INDEX)
        .await
        .expect("a transient persist failure must be retried, not reported to the user");

    let view = backend
        .identity_funding_account(&seed_hash, fault_topup_account_type())
        .await
        .expect("probe the funding account")
        .expect("the account must survive a retried transient failure");
    assert!(
        view.managed,
        "the managed collection must keep the account too — funding-address \
         derivation reads both sides",
    );
    assert!(
        !backend.registration_persist_buffer_is_staged(),
        "a successful retry must leave nothing staged",
    );

    backend.shutdown().await;
    assert_eq!(
        persisted_account_registration_rows(dir.path(), "identity_topup", FAULT_TOPUP_INDEX),
        1,
        "the retried write must have made the registration durable",
    );
}

/// When the retry budget runs out while the failure is still transient, the
/// account stays in memory and the next provisioning attempt finishes the
/// write instead of taking the idempotent early return.
///
/// Reporting success on the second call would leave the row staged forever:
/// the account is live in memory, absent from the manifest, and every launch
/// after this one re-derives nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_exhausted_transient_persist_budget_keeps_memory_and_the_next_attempt_rewrites_it() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (ctx, sender) = offline_testnet_context_at(dir.path());
    ctx.ensure_wallet_backend(sender)
        .await
        .expect("ensure_wallet_backend should succeed offline");
    let backend = ctx.wallet_backend().expect("backend wired");

    let seed = crate::test_support::keys::seed();
    let (seed_hash, _wallet_arc) = register_test_wallet(&ctx, &backend, seed, "exhausted").await;

    // One fault per `store` the retry budget allows — every attempt resupplies
    // the entries. Sizing the queue to the budget exactly leaves nothing armed
    // for the follow-up call.
    backend.arm_registration_persist_faults([PersistenceErrorKind::Transient; 4]);
    let error = backend
        .ensure_identity_funding_accounts(&seed_hash, &seed, FAULT_TOPUP_INDEX)
        .await
        .expect_err("an exhausted retry budget must surface as a typed error");
    assert!(
        matches!(error, TaskError::IdentityFundingAccountPersistBusy { .. }),
        "a still-retryable failure must use the busy variant, got {error:?}",
    );

    let view = backend
        .identity_funding_account(&seed_hash, fault_topup_account_type())
        .await
        .expect("probe the funding account")
        .expect("a still-staged registration must not have its account removed");
    assert!(view.managed, "both collections must keep the account");
    assert!(
        backend.registration_persist_buffer_is_staged(),
        "the changeset must still be staged for a later rewrite",
    );

    // The next attempt sees both collections populated. It must rewrite the
    // pending registration rather than short-circuit on the presence guards.
    backend
        .ensure_identity_funding_accounts(&seed_hash, &seed, FAULT_TOPUP_INDEX)
        .await
        .expect("the follow-up attempt must rewrite the pending registration");
    assert!(
        !backend.registration_persist_buffer_is_staged(),
        "the follow-up attempt must leave nothing staged",
    );

    backend.shutdown().await;
    assert_eq!(
        persisted_account_registration_rows(dir.path(), "identity_topup", FAULT_TOPUP_INDEX),
        1,
        "the staged registration must reach the manifest once the blip clears",
    );
}

/// A terminal persister failure discards the staged changeset, so the account
/// must leave memory — otherwise the presence guards make every later attempt
/// report success on a row that was never written.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_terminal_registration_persist_failure_rolls_back_the_in_memory_account() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (ctx, sender) = offline_testnet_context_at(dir.path());
    ctx.ensure_wallet_backend(sender)
        .await
        .expect("ensure_wallet_backend should succeed offline");
    let backend = ctx.wallet_backend().expect("backend wired");

    let seed = crate::test_support::keys::seed();
    let (seed_hash, _wallet_arc) = register_test_wallet(&ctx, &backend, seed, "terminal").await;

    backend.arm_registration_persist_faults([PersistenceErrorKind::Fatal]);
    let error = backend
        .ensure_identity_funding_accounts(&seed_hash, &seed, FAULT_TOPUP_INDEX)
        .await
        .expect_err("a terminal persist failure must surface as a typed error");
    assert!(
        matches!(error, TaskError::IdentityFundingAccountPersistFailed { .. }),
        "the persist failure must keep its dedicated variant, got {error:?}",
    );
    assert!(
        backend
            .identity_funding_account(&seed_hash, fault_topup_account_type())
            .await
            .expect("probe the funding account")
            .is_none(),
        "a discarded changeset must take the in-memory account with it",
    );

    // With the fault queue empty, a retry re-creates and re-persists.
    backend
        .ensure_identity_funding_accounts(&seed_hash, &seed, FAULT_TOPUP_INDEX)
        .await
        .expect("the retry must re-create and re-persist the account");

    backend.shutdown().await;
    assert_eq!(
        persisted_account_registration_rows(dir.path(), "identity_topup", FAULT_TOPUP_INDEX),
        1,
        "the retry must have made the registration durable",
    );
}

/// A terminal failure must only evict what the failing call itself created.
///
/// A call rewrites every registration still pending on the wallet, not just
/// its own, so its `pending` set includes entries inherited from earlier
/// attempts. Its failure says nothing about those: a foreign flush may already
/// have made them durable, and the next attempt rewrites them regardless.
/// Evicting them as collateral would drop an account that can be on disk —
/// memory-without-disk's mirror image — so they keep both their account and
/// their pending marker, and a durable account is never touched at all.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_terminal_failure_keeps_inherited_pending_registrations_for_the_next_attempt() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (ctx, sender) = offline_testnet_context_at(dir.path());
    ctx.ensure_wallet_backend(sender)
        .await
        .expect("ensure_wallet_backend should succeed offline");
    let backend = ctx.wallet_backend().expect("backend wired");

    let seed = crate::test_support::keys::seed();
    let (seed_hash, _wallet_arc) = register_test_wallet(&ctx, &backend, seed, "inherited").await;

    // Leave the top-up registration pending.
    backend.arm_registration_persist_faults([PersistenceErrorKind::Transient; 4]);
    backend
        .ensure_identity_funding_accounts(&seed_hash, &seed, FAULT_TOPUP_INDEX)
        .await
        .expect_err("the exhausted budget must surface");

    // The next call creates nothing — both accounts are already in memory — so
    // its only work is rewriting the inherited pending registration, and that
    // is what fails terminally here.
    backend.arm_registration_persist_faults([PersistenceErrorKind::Fatal]);
    backend
        .ensure_identity_funding_accounts(&seed_hash, &seed, FAULT_TOPUP_INDEX)
        .await
        .expect_err("a terminal rewrite must surface");

    assert!(
        backend
            .identity_funding_account(
                &seed_hash,
                dash_sdk::dpp::key_wallet::AccountType::IdentityRegistration,
            )
            .await
            .expect("probe the registration account")
            .is_some(),
        "a durable account must survive another account's failed rewrite",
    );
    assert!(
        backend
            .identity_funding_account(&seed_hash, fault_topup_account_type())
            .await
            .expect("probe the top-up account")
            .is_some(),
        "an inherited pending account must not be evicted as collateral — its \
         row may already be durable by another route",
    );
    assert!(
        backend.has_pending_account_registrations(&seed_hash),
        "the inherited registration must stay pending so the next attempt \
         rewrites it",
    );

    backend
        .ensure_identity_funding_accounts(&seed_hash, &seed, FAULT_TOPUP_INDEX)
        .await
        .expect("a clean retry must rewrite the pending top-up registration");

    backend.shutdown().await;
    assert_eq!(
        persisted_account_registration_rows(dir.path(), "identity_topup", FAULT_TOPUP_INDEX),
        1,
        "the retry must have made the top-up registration durable",
    );
}

/// A write that another caller drains and loses must not be reported as saved.
///
/// The persister buffer is shared per wallet, not owned by this call site, and
/// `flush` answers `Ok(())` when it finds nothing staged. Upstream writes into
/// that buffer constantly and swallows its own terminal failures, which take
/// the whole merged changeset — this registration included — with them. A
/// retry that only re-flushes therefore cannot tell "my row was committed"
/// from "my row was thrown away by somebody else", and reporting success there
/// strands an asset lock against a credit-output path that exists only in RAM.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_registration_lost_by_a_foreign_buffer_drain_is_rewritten_not_reported_saved() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (ctx, sender) = offline_testnet_context_at(dir.path());
    ctx.ensure_wallet_backend(sender)
        .await
        .expect("ensure_wallet_backend should succeed offline");
    let backend = ctx.wallet_backend().expect("backend wired");

    let seed = crate::test_support::keys::seed();
    let (seed_hash, _wallet_arc) = register_test_wallet(&ctx, &backend, seed, "foreign").await;

    backend.arm_registration_persist_faults([PersistenceErrorKind::Transient; 4]);
    backend
        .ensure_identity_funding_accounts(&seed_hash, &seed, FAULT_TOPUP_INDEX)
        .await
        .expect_err("the exhausted budget must surface");

    // An unrelated wallet write drains the shared buffer and dies terminally:
    // the staged registration is gone and this call site is never told.
    backend.discard_staged_registration_buffer();

    backend
        .ensure_identity_funding_accounts(&seed_hash, &seed, FAULT_TOPUP_INDEX)
        .await
        .expect("the follow-up attempt must rewrite the lost registration");
    assert!(
        backend
            .identity_funding_account(&seed_hash, fault_topup_account_type())
            .await
            .expect("probe the funding account")
            .is_some(),
        "the account must still be live in memory after a successful rewrite",
    );

    backend.shutdown().await;
    assert_eq!(
        persisted_account_registration_rows(dir.path(), "identity_topup", FAULT_TOPUP_INDEX),
        1,
        "success must mean the row is in the manifest, not merely that some \
         flush returned Ok",
    );
}

/// The same loss, inside a single retry loop, must also be rewritten.
///
/// After a transient `store` parks the changeset, the backoff window belongs
/// to everyone: an unrelated writer can drain the shared buffer and lose it
/// terminally before this call's next attempt. A retry that only re-flushes
/// would read `Ok(())` off an empty buffer and report a saved registration
/// that no longer exists anywhere.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_registration_lost_between_retries_is_rewritten_not_reported_saved() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (ctx, sender) = offline_testnet_context_at(dir.path());
    ctx.ensure_wallet_backend(sender)
        .await
        .expect("ensure_wallet_backend should succeed offline");
    let backend = ctx.wallet_backend().expect("backend wired");

    let seed = crate::test_support::keys::seed();
    let (seed_hash, _wallet_arc) = register_test_wallet(&ctx, &backend, seed, "between").await;

    // The first `store` parks the changeset; before the retry runs, an
    // unrelated writer drains the shared buffer and loses it.
    backend.arm_registration_persist_faults([PersistenceErrorKind::Transient]);
    backend.discard_staged_registration_buffer_before_write(2);

    backend
        .ensure_identity_funding_accounts(&seed_hash, &seed, FAULT_TOPUP_INDEX)
        .await
        .expect("the retry must rewrite the lost registration, not ride the buffer");

    backend.shutdown().await;
    assert_eq!(
        persisted_account_registration_rows(dir.path(), "identity_topup", FAULT_TOPUP_INDEX),
        1,
        "reporting success means the row is in the manifest — a flush that found \
         an empty buffer proves nothing",
    );
}

/// `Constraint` is the third terminal kind and must behave exactly like
/// `Fatal`. `PersistenceErrorKind` is deliberately not `#[non_exhaustive]` so
/// that a new kind breaks every consumer match — pinning this branch is what
/// makes that guarantee worth something here.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_constraint_registration_persist_failure_rolls_back_the_in_memory_account() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (ctx, sender) = offline_testnet_context_at(dir.path());
    ctx.ensure_wallet_backend(sender)
        .await
        .expect("ensure_wallet_backend should succeed offline");
    let backend = ctx.wallet_backend().expect("backend wired");

    let seed = crate::test_support::keys::seed();
    let (seed_hash, _wallet_arc) = register_test_wallet(&ctx, &backend, seed, "constraint").await;

    backend.arm_registration_persist_faults([PersistenceErrorKind::Constraint]);
    let error = backend
        .ensure_identity_funding_accounts(&seed_hash, &seed, FAULT_TOPUP_INDEX)
        .await
        .expect_err("a constraint violation must surface as a typed error");
    assert!(
        matches!(error, TaskError::IdentityFundingAccountPersistFailed { .. }),
        "the persist failure must keep its dedicated variant, got {error:?}",
    );
    let text = error.to_string();
    assert!(
        !text.contains("disk") && !text.contains("account"),
        "a constraint violation has nothing to do with disk space: {text}",
    );
    assert!(
        backend
            .identity_funding_account(&seed_hash, fault_topup_account_type())
            .await
            .expect("probe the funding account")
            .is_none(),
        "a constraint violation is terminal, so the account must leave memory",
    );
    assert!(
        !backend.has_pending_account_registrations(&seed_hash),
        "a terminal failure must leave nothing pending to rewrite",
    );

    backend.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_terminal_retry_preserves_a_registration_committed_by_another_writer() {
    assert_terminal_retry_preserves_registration(true).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_terminal_retry_keeps_a_discarded_registration_pending_for_rewrite() {
    assert_terminal_retry_preserves_registration(false).await;
}

async fn assert_terminal_retry_preserves_registration(foreign_commit: bool) {
    let dir = tempfile::tempdir().expect("tempdir");
    let (ctx, sender) = offline_testnet_context_at(dir.path());
    ctx.ensure_wallet_backend(sender)
        .await
        .expect("ensure_wallet_backend should succeed offline");
    let backend = ctx.wallet_backend().expect("backend wired");

    let seed = crate::test_support::keys::seed();
    let (seed_hash, _wallet_arc) = register_test_wallet(&ctx, &backend, seed, "escalate").await;

    // Transient on the first `store`, then terminal on the retry.
    backend.arm_registration_persist_faults([
        PersistenceErrorKind::Transient,
        PersistenceErrorKind::Fatal,
    ]);
    if foreign_commit {
        backend.commit_staged_registration_buffer_before_write(2);
    }
    let error = backend
        .ensure_identity_funding_accounts(&seed_hash, &seed, FAULT_TOPUP_INDEX)
        .await
        .expect_err("the escalated failure must surface");
    assert!(matches!(
        error,
        TaskError::IdentityFundingAccountPersistFailed { .. }
    ));
    assert_eq!(
        persisted_account_registration_rows(dir.path(), "identity_topup", FAULT_TOPUP_INDEX),
        i64::from(foreign_commit),
        "the foreign writer determines whether the row is already durable",
    );

    let account = backend
        .identity_funding_account(&seed_hash, fault_topup_account_type())
        .await
        .expect("probe the funding account")
        .expect("an earlier transient failure makes durability ambiguous");
    assert!(account.managed);
    assert!(
        !backend.registration_persist_buffer_is_staged(),
        "a terminal failure must take the staged changeset with it",
    );
    assert!(
        backend.has_pending_account_registrations(&seed_hash),
        "an ambiguous write must remain pending for an idempotent rewrite",
    );

    backend
        .ensure_identity_funding_accounts(&seed_hash, &seed, FAULT_TOPUP_INDEX)
        .await
        .expect("the next attempt must rewrite the pending registration");
    assert!(!backend.has_pending_account_registrations(&seed_hash));
    assert_eq!(
        backend
            .identity_funding_account(&seed_hash, fault_topup_account_type())
            .await
            .unwrap(),
        Some(account),
    );
    backend.shutdown().await;
    assert_eq!(
        persisted_account_registration_rows(dir.path(), "identity_topup", FAULT_TOPUP_INDEX),
        1,
        "the rewrite must leave exactly one durable registration",
    );
}

/// Removing a wallet must drop its pending registrations.
///
/// A same-seed re-import computes the same upstream `WalletId`, so a marker
/// left behind would be inherited by the fresh wallet and rewritten against
/// accounts it never provisioned.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn removing_a_wallet_drops_its_pending_account_registrations() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (ctx, sender) = offline_testnet_context_at(dir.path());
    ctx.ensure_wallet_backend(sender)
        .await
        .expect("ensure_wallet_backend should succeed offline");
    let backend = ctx.wallet_backend().expect("backend wired");

    let seed = crate::test_support::keys::seed();
    let (seed_hash, _wallet_arc) = register_test_wallet(&ctx, &backend, seed, "removed").await;

    backend.arm_registration_persist_faults([PersistenceErrorKind::Transient; 4]);
    backend
        .ensure_identity_funding_accounts(&seed_hash, &seed, FAULT_TOPUP_INDEX)
        .await
        .expect_err("the exhausted budget must surface");
    assert!(
        backend.has_pending_account_registrations(&seed_hash),
        "the registration must be recorded as pending before removal",
    );

    let wallet_id = backend.registered_wallet_id(&seed_hash).expect("wallet id");
    backend
        .forget_wallet_local_state(&seed_hash, Some(wallet_id))
        .expect("forget wallet local state");

    assert!(
        !backend.has_pending_account_registrations(&seed_hash),
        "wallet removal must drop the pending registration, or a same-seed \
         re-import inherits it",
    );

    backend.shutdown().await;
}

/// Provisioning two funding accounts on one wallet must not overlap.
///
/// Each call reads the wallet's pending-registration set, releases the manager
/// guard for the persist, and writes the set back. Overlapping calls interleave
/// those read-modify-write cycles, so one call's bookkeeping lands on top of
/// the other's and a registration that never reached the manifest is left with
/// nothing recorded to rewrite it. Serialising per wallet is what makes the
/// pending set safe to reason about; the manager guard used to do it by
/// accident, and no longer does.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn provisioning_two_funding_accounts_on_one_wallet_does_not_overlap() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (ctx, sender) = offline_testnet_context_at(dir.path());
    ctx.ensure_wallet_backend(sender)
        .await
        .expect("ensure_wallet_backend should succeed offline");
    let backend = ctx.wallet_backend().expect("backend wired");

    let seed = crate::test_support::keys::seed();
    let (seed_hash, _wallet_arc) = register_test_wallet(&ctx, &backend, seed, "concurrent").await;

    // Enough transient faults that both calls sit in their retry windows at
    // the same time if nothing serialises them.
    backend.arm_registration_persist_faults([PersistenceErrorKind::Transient; 8]);

    let first = {
        let backend = backend.clone();
        tokio::spawn(async move {
            backend
                .ensure_identity_funding_accounts(&seed_hash, &seed, 11)
                .await
        })
    };
    let second = {
        let backend = backend.clone();
        tokio::spawn(async move {
            backend
                .ensure_identity_funding_accounts(&seed_hash, &seed, 12)
                .await
        })
    };
    let _ = first.await.expect("join first");
    let _ = second.await.expect("join second");

    assert_eq!(
        backend.provisioning_high_water(),
        1,
        "two provisioning calls on one wallet overlapped; their pending-registration \
         bookkeeping can then clobber each other",
    );

    backend.shutdown().await;
}

/// A pending registration must not outlive the wallet it belongs to.
///
/// `forget_wallet_local_state` is the synchronous cleanup path and cannot take
/// the (async) provisioning lock, so a provisioning call already inside its
/// retry window can still be running when the wallet is removed and record its
/// marker afterwards. A same-seed re-import recomputes the identical
/// `WalletId`, so that leftover would be inherited by the fresh wallet and
/// rewritten against accounts it never provisioned — exactly what the prune
/// exists to stop. Recording is therefore refused once the wallet is gone.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pending_registration_recorded_after_wallet_removal_is_refused() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (ctx, sender) = offline_testnet_context_at(dir.path());
    ctx.ensure_wallet_backend(sender)
        .await
        .expect("ensure_wallet_backend should succeed offline");
    let backend = ctx.wallet_backend().expect("backend wired");

    let seed = crate::test_support::keys::seed();
    let (seed_hash, _wallet_arc) = register_test_wallet(&ctx, &backend, seed, "outlive").await;
    let wallet_id = backend.registered_wallet_id(&seed_hash).expect("wallet id");

    // Provision once so a real account xpub is available to record.
    backend
        .ensure_identity_funding_accounts(&seed_hash, &seed, FAULT_TOPUP_INDEX)
        .await
        .expect("provision identity funding accounts");
    let account_xpub = backend
        .identity_funding_account(&seed_hash, fault_topup_account_type())
        .await
        .expect("probe the funding account")
        .expect("the top-up account must be live in memory")
        .account_xpub;

    backend
        .forget_wallet_local_state(&seed_hash, Some(wallet_id))
        .expect("forget wallet local state");

    // The tail of a provisioning call that was still in flight when the wallet
    // was removed: it reaches its bookkeeping after the prune has run.
    backend
        .record_pending_account_registration_for_test(wallet_id, FAULT_TOPUP_INDEX, account_xpub)
        .expect("recording must not error, only decline");

    assert!(
        !backend.has_pending_account_registrations_for(wallet_id),
        "a pending registration recorded after the wallet was removed outlives \
         it, and a same-seed re-import inherits it",
    );

    backend.shutdown().await;
}

/// Identity index the persist-failure tests provision a top-up account for.
///
/// Per-index top-up accounts are the funding accounts DET actually creates:
/// every other identity-funding account type is pre-created and persisted when
/// the wallet is registered, so provisioning them takes the idempotent early
/// return and never reaches the persist path under test.
const FAULT_TOPUP_INDEX: u32 = 11;

fn fault_topup_account_type() -> dash_sdk::dpp::key_wallet::AccountType {
    dash_sdk::dpp::key_wallet::AccountType::IdentityTopUp {
        registration_index: ChildIndex::new_const(FAULT_TOPUP_INDEX),
    }
}

/// An identity publishing real public keys. `Identity::create_basic_identity`
/// publishes none, and a key-less identity persists no `identity_keys` rows —
/// the very rows whose mis-filing bricks a wallet at load time.
fn keyed_test_identity() -> dash_sdk::dpp::identity::Identity {
    use dash_sdk::dpp::identity::identity_public_key::accessors::v0::IdentityPublicKeyGettersV0;
    use dash_sdk::dpp::identity::{Identity, IdentityPublicKey};
    use dash_sdk::dpp::version::PlatformVersion;
    use dash_sdk::platform::Identifier;

    let platform_version = PlatformVersion::latest();
    let keys = (0..3u32)
        .map(|i| {
            let key = IdentityPublicKey::random_key(i, Some(u64::from(i) + 1), platform_version);
            (key.id(), key)
        })
        .collect();
    Identity::new_with_id_and_keys(Identifier::random(), keys, platform_version)
        .expect("identity with keys")
}

/// Register a wallet the way production does — vault seed envelope
/// ([`AppContext::register_wallet`]) plus upstream manager registration — so
/// both JIT secret sessions and identity ops work in an offline test.
async fn register_test_wallet(
    ctx: &Arc<AppContext>,
    backend: &WalletBackend,
    seed: [u8; 64],
    alias: &str,
) -> (WalletSeedHash, Arc<RwLock<Wallet>>) {
    let wallet = Wallet::new_from_seed(seed, Network::Testnet, Some(alias.to_string()), None)
        .expect("build wallet");
    let (seed_hash, wallet_arc) = ctx
        .register_wallet(wallet, &seed, WalletOrigin::Fresh)
        .expect("register wallet with the context");
    backend
        .register_wallet_from_seed(&seed_hash, &seed, Some(0))
        .await
        .expect("register wallet with the upstream manager");
    (seed_hash, wallet_arc)
}

/// Count `identity_keys` rows that have no `identities` row under the same
/// wallet. That is exactly the shape upstream's rehydration merge rejects with
/// `OrphanedIdentityEntry`, which fails the whole wallet load — so any non-zero
/// count means at least one wallet will refuse to open on the next launch.
fn orphaned_identity_key_rows(data_dir: &std::path::Path) -> i64 {
    let connection = rusqlite::Connection::open_with_flags(
        wallet_database_path(data_dir, Network::Testnet),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .expect("open the wallet persister read-only");
    connection
        .query_row(
            "SELECT COUNT(*) FROM identity_keys k \
             LEFT JOIN identities i \
               ON i.identity_id = k.identity_id AND i.wallet_id = k.wallet_id \
             WHERE i.identity_id IS NULL",
            [],
            |row| row.get(0),
        )
        .expect("count orphaned identity_keys rows")
}

/// Dispatch a wallet-funded top-up of `identity` paid from `wallet`, through
/// the real task entry point. Offline it always fails (no funding UTXOs); every
/// caller here asserts on the persisted side effects, not on the outcome.
async fn dispatch_wallet_funded_top_up(
    ctx: &Arc<AppContext>,
    sender: &SenderAsync<TaskResult>,
    identity: &crate::model::qualified_identity::QualifiedIdentity,
    wallet: &Arc<RwLock<Wallet>>,
    identity_index: u32,
) -> TaskError {
    use crate::backend_task::identity::{
        IdentityTask, IdentityTopUpInfo, TopUpIdentityFundingMethod,
    };

    let task = IdentityTask::TopUpIdentity(IdentityTopUpInfo {
        qualified_identity: identity.clone(),
        wallet: Arc::clone(wallet),
        identity_funding_method: TopUpIdentityFundingMethod::FundWithWallet(
            100_000,
            identity_index,
            0,
        ),
    });
    ctx.run_identity_task(task, &ctx.sdk(), sender.clone())
        .await
        .expect_err("an offline top-up cannot fund an asset lock, so it cannot report success")
}

/// Topping up an identity from a wallet that does not own it must leave the
/// paying wallet's upstream identity state untouched. Filing another wallet's
/// identity under the payer writes `identity_keys` rows the payer's next load
/// cannot resolve, and that wallet then fails to open at all.
///
/// The dispatched `QualifiedIdentity` carries BOTH wallets in
/// `associated_wallets` — exactly what `hydrate_stored_identity` fills in — so
/// an ownership guard written against that field cannot pass this test.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cross_wallet_top_up_leaves_the_paying_wallets_identity_state_intact() {
    let (ctx, sender, tmp) = offline_testnet_context();
    ctx.ensure_wallet_backend(sender.clone())
        .await
        .expect("ensure_wallet_backend should succeed offline");
    let backend = ctx.wallet_backend().expect("backend wired");

    let (owner_hash, owner_arc) =
        register_test_wallet(&ctx, &backend, crate::test_support::keys::seed(), "owner").await;
    let (payer_hash, payer_arc) =
        register_test_wallet(&ctx, &backend, crate::test_support::keys::seed(), "payer").await;

    // The identity belongs to the owner wallet, at its index 0, and is already
    // registered upstream there — the steady state a reconcile leaves behind.
    let mut foreign = wallet_owned_qualified_identity(Some(0));
    foreign.identity = keyed_test_identity();
    foreign.associated_wallets = std::collections::BTreeMap::from([
        (owner_hash, Arc::clone(&owner_arc)),
        (payer_hash, Arc::clone(&payer_arc)),
    ]);
    ctx.insert_local_qualified_identity(&foreign, &Some((owner_hash, 0)))
        .expect("link the identity to the owner wallet");
    backend
        .ensure_identity_managed(&owner_hash, &foreign.identity, 0)
        .await
        .expect("the owner wallet may manage its own identity");

    // The op must fail on funding, not on a routing guard — otherwise the
    // assertions below would hold for the wrong reason.
    let error = dispatch_wallet_funded_top_up(&ctx, &sender, &foreign, &payer_arc, 0).await;
    assert!(
        !matches!(
            error,
            TaskError::IdentityNotWalletOwned { .. } | TaskError::IdentityIndexMismatch { .. }
        ),
        "paying for another wallet's identity must reach funding, not be rejected as unowned: \
         {error:?}"
    );

    assert_eq!(
        orphaned_identity_key_rows(tmp.path()),
        0,
        "paying for another wallet's identity must not leave identity_keys rows \
         the next wallet load cannot resolve"
    );
    assert!(
        backend
            .ensure_identity_managed(&payer_hash, &foreign.identity, 0)
            .await
            .expect("ensure_identity_managed on the payer"),
        "the paying wallet must not have adopted an identity it does not own"
    );

    backend.shutdown().await;
}

/// A cross-wallet top-up must not displace the paying wallet's OWN identity at
/// the same registration index. Upstream files a managed identity by
/// `(wallet, index)`, so writing a foreign identity into an occupied slot makes
/// the wallet's own identity resolve to the intruder — and the next top-up of
/// the wallet's own identity would then be submitted for the foreign one.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cross_wallet_top_up_never_displaces_the_paying_wallets_own_identity() {
    use dash_sdk::dpp::identity::accessors::IdentityGettersV0;

    let (ctx, sender, _tmp) = offline_testnet_context();
    ctx.ensure_wallet_backend(sender.clone())
        .await
        .expect("ensure_wallet_backend should succeed offline");
    let backend = ctx.wallet_backend().expect("backend wired");

    let (owner_hash, _owner_arc) =
        register_test_wallet(&ctx, &backend, crate::test_support::keys::seed(), "owner").await;
    let (payer_hash, payer_arc) =
        register_test_wallet(&ctx, &backend, crate::test_support::keys::seed(), "payer").await;

    // The payer's own identity occupies its index 0.
    let mut own = wallet_owned_qualified_identity(Some(0));
    own.identity = keyed_test_identity();
    ctx.insert_local_qualified_identity(&own, &Some((payer_hash, 0)))
        .expect("link the payer's own identity");
    backend
        .ensure_identity_managed(&payer_hash, &own.identity, 0)
        .await
        .expect("the payer may manage its own identity");

    // A foreign identity sitting at index 0 of the owner wallet.
    let mut foreign = wallet_owned_qualified_identity(Some(0));
    foreign.identity = keyed_test_identity();
    ctx.insert_local_qualified_identity(&foreign, &Some((owner_hash, 0)))
        .expect("link the identity to the owner wallet");

    let _error = dispatch_wallet_funded_top_up(&ctx, &sender, &foreign, &payer_arc, 0).await;

    assert_eq!(
        backend
            .resolved_managed_identity_id(&payer_hash, &own.identity.id())
            .await,
        Some(own.identity.id()),
        "the paying wallet's own identity must still resolve to itself"
    );

    backend.shutdown().await;
}

/// A wallet-funded top-up too small to cover the network fee is refused by the
/// task itself. The wallet backend is never started here, so the refusal cannot
/// have built or sent a funding transaction.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn top_up_below_the_network_fee_is_refused_before_the_wallet_is_touched() {
    use crate::backend_task::identity::{
        IdentityTask, IdentityTopUpInfo, TopUpIdentityFundingMethod,
    };

    let (ctx, sender, _tmp) = offline_testnet_context();
    let wallet = Wallet::new_from_seed(
        crate::test_support::keys::seed(),
        Network::Testnet,
        None,
        None,
    )
    .expect("build wallet");
    let task = IdentityTask::TopUpIdentity(IdentityTopUpInfo {
        qualified_identity: wallet_owned_qualified_identity(Some(0)),
        wallet: Arc::new(RwLock::new(wallet)),
        identity_funding_method: TopUpIdentityFundingMethod::FundWithWallet(5_237, 0, 0),
    });

    let error = ctx
        .run_identity_task(task, &ctx.sdk(), sender)
        .await
        .expect_err("a top-up below the network fee must be refused");

    assert!(
        matches!(
            error,
            TaskError::AssetLockAmountBelowNetworkFee {
                amount_duffs: 5_237,
                ..
            }
        ),
        "expected AssetLockAmountBelowNetworkFee, got: {error:?}"
    );
    assert!(
        ctx.wallet_backend().is_err(),
        "refusing the amount must not start the wallet backend"
    );
}

/// A funding transaction the wallet already holds, too small for the network
/// fee, is refused by every task that can be given one — at once, so before
/// anything is signed or sent.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn existing_funding_below_the_network_fee_is_refused_by_every_task_that_takes_one() {
    use crate::backend_task::BackendTask;
    use crate::backend_task::identity::{
        IdentityTask, IdentityTopUpInfo, RegisterIdentityFundingMethod, TopUpIdentityFundingMethod,
        build_identity_registration_with_seed,
    };
    use crate::backend_task::wallet::WalletTask;
    use crate::model::asset_lock::confirmed_funding_for_test;
    use dash_sdk::dpp::address_funds::PlatformAddress;

    let (ctx, sender, _tmp) = offline_testnet_context();
    let seed = crate::test_support::keys::seed();
    let wallet = Wallet::new_from_seed(seed, Network::Testnet, None, None).expect("build wallet");
    let seed_hash = wallet.seed_hash();
    ctx.register_wallet(wallet, &seed, WalletOrigin::Fresh)
        .expect("register wallet");
    // The first wallet task starts the backend and registers the wallet in it.
    ctx.run_backend_task(
        BackendTask::WalletTask(WalletTask::ListTrackedAssetLocks { seed_hash }),
        sender.clone(),
    )
    .await
    .expect("start the wallet backend");
    let funding = confirmed_funding_for_test(1, 5_237);
    let out_point = funding.out_point;
    ctx.wallet_backend()
        .expect("wallet backend")
        .track_asset_lock_for_test(&seed_hash, funding)
        .await;
    let wallet = ctx.wallet_arc(&seed_hash).expect("wallet");

    let top_up = IdentityTask::TopUpIdentity(IdentityTopUpInfo {
        qualified_identity: wallet_owned_qualified_identity(Some(0)),
        wallet: Arc::clone(&wallet),
        identity_funding_method: TopUpIdentityFundingMethod::UseAssetLock {
            out_point,
            identity_index: 0,
            top_up_index: 0,
        },
    });
    let mut creation = build_identity_registration_with_seed(&ctx, &wallet, &seed, 0, 0)
        .expect("registration info");
    creation.identity_funding_method = RegisterIdentityFundingMethod::UseAssetLock {
        out_point,
        identity_index: 0,
    };
    let recipient =
        std::collections::BTreeMap::from([(PlatformAddress::P2pkh([0x21u8; 20]), None)]);

    let sdk = ctx.sdk();
    let refusals = [
        tokio::time::timeout(
            REFUSAL_DEADLINE,
            ctx.run_identity_task(top_up, &sdk, sender.clone()),
        )
        .await,
        tokio::time::timeout(
            REFUSAL_DEADLINE,
            ctx.run_identity_task(IdentityTask::RegisterIdentity(creation), &sdk, sender),
        )
        .await,
        tokio::time::timeout(
            REFUSAL_DEADLINE,
            ctx.fund_platform_address_from_asset_lock(seed_hash, out_point, recipient),
        )
        .await,
    ];
    for (task, refusal) in ["top-up", "identity creation", "address funding"]
        .into_iter()
        .zip(refusals)
    {
        assert!(
            matches!(
                refusal,
                Ok(Err(TaskError::ExistingFundingBelowNetworkFee {
                    amount_duffs: 5_237,
                    ..
                }))
            ),
            "{task}: expected ExistingFundingBelowNetworkFee, got: {refusal:?}"
        );
    }
}

/// How long a task may take to refuse a funding it must not use.
const REFUSAL_DEADLINE: std::time::Duration = std::time::Duration::from_secs(30);

/// Creating an identity with a funding too small for the fee the network takes
/// for its keys is refused by the task itself, before the wallet backend — not
/// started here — is asked for anything.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn identity_creation_below_the_network_fee_is_refused_before_the_wallet_is_touched() {
    use crate::backend_task::identity::{IdentityTask, build_identity_registration_with_seed};

    let (ctx, sender, _tmp) = offline_testnet_context();
    let seed = crate::test_support::keys::seed();
    let wallet = Arc::new(RwLock::new(
        Wallet::new_from_seed(seed, Network::Testnet, None, None).expect("build wallet"),
    ));
    // 0.002 DASH covers the base of the fee, but not the share of any key.
    let info = build_identity_registration_with_seed(&ctx, &wallet, &seed, 0, 200_000)
        .expect("registration info");
    let key_count = info
        .keys
        .to_public_keys_map(ctx.platform_version())
        .expect("public keys")
        .len() as u64;

    let error = ctx
        .run_identity_task(IdentityTask::RegisterIdentity(info), &ctx.sdk(), sender)
        .await
        .expect_err("a funding below the network fee must be refused");

    assert!(
        matches!(
            error,
            TaskError::AssetLockAmountBelowNetworkFee { amount_duffs: 200_000, minimum_duffs }
                if minimum_duffs == 202_000 + 6_500 * key_count
        ),
        "expected AssetLockAmountBelowNetworkFee for {key_count} keys, got: {error:?}"
    );
    assert!(
        ctx.wallet_backend().is_err(),
        "refusing the amount must not start the wallet backend"
    );
}

/// Funding a Platform address with an amount the network would refuse is
/// stopped by the task itself in both fee modes; the smallest accepted amount
/// gets past the check and only then needs the wallet backend.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn platform_address_funding_below_the_network_fee_is_refused_before_the_wallet_is_touched() {
    use dash_sdk::dpp::address_funds::PlatformAddress;

    let (ctx, _sender, _tmp) = offline_testnet_context();
    let seed_hash = [0x7Bu8; 32];
    let destination = PlatformAddress::P2pkh([0x21u8; 20]);

    // (fee taken from the amount, smallest amount the network accepts). With
    // the fee on top, the fee estimate already covers what the network
    // requires, so the smallest amount a recipient may receive binds.
    for (fee_from_amount, minimum) in [(true, 56_000u64), (false, 500u64)] {
        let error = ctx
            .fund_platform_address_from_wallet_utxos(
                seed_hash,
                minimum - 1,
                destination,
                fee_from_amount,
            )
            .await
            .expect_err("a funding below the network fee must be refused");
        assert!(
            matches!(
                error,
                TaskError::AssetLockAmountBelowNetworkFee { amount_duffs, minimum_duffs }
                    if amount_duffs == minimum - 1 && minimum_duffs == minimum
            ),
            "fee from amount = {fee_from_amount}: expected a refusal at {minimum}, got: {error:?}"
        );

        let error = ctx
            .fund_platform_address_from_wallet_utxos(
                seed_hash,
                minimum,
                destination,
                fee_from_amount,
            )
            .await
            .expect_err("an offline context cannot fund anything");
        assert!(
            matches!(error, TaskError::WalletBackendNotYetWired),
            "fee from amount = {fee_from_amount}: {minimum} must pass the check, got: {error:?}"
        );
    }
}

/// The cold-boot/unlock reconcile registers only the identities its own wallet
/// is linked to. An identity linked to a different wallet must stay out of this
/// wallet's manager, whatever the in-memory `associated_wallets` map holds.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reconcile_managed_identities_skips_identities_linked_to_another_wallet() {
    let (ctx, sender, _tmp) = offline_testnet_context();
    ctx.ensure_wallet_backend(sender)
        .await
        .expect("ensure_wallet_backend should succeed offline");
    let backend = ctx.wallet_backend().expect("backend wired");

    let (owner_hash, _owner_arc) =
        register_test_wallet(&ctx, &backend, crate::test_support::keys::seed(), "owner").await;
    let (other_hash, _other_arc) =
        register_test_wallet(&ctx, &backend, crate::test_support::keys::seed(), "other").await;

    let foreign = wallet_owned_qualified_identity(Some(0));
    ctx.insert_local_qualified_identity(&foreign, &Some((owner_hash, 0)))
        .expect("link the identity to the owner wallet");

    ctx.reconcile_managed_identities(&backend, &other_hash)
        .await;

    assert!(
        backend
            .ensure_identity_managed(&other_hash, &foreign.identity, 0)
            .await
            .expect("ensure_identity_managed on the unrelated wallet"),
        "reconcile must not register another wallet's identity"
    );

    backend.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn remove_wallet_keeps_upgrade_backups_without_backend() {
    let (ctx, _sender, _tmp) = offline_testnet_context();
    assert!(ctx.wallet_backend().is_err());
    let wallet = crate::model::wallet::Wallet::new_from_seed(
        crate::test_support::keys::seed(),
        Network::Testnet,
        None,
        None,
    )
    .expect("build wallet");
    let seed_hash = wallet.seed_hash();
    ctx.wallet_context()
        .insert_test_wallet(seed_hash, Arc::new(RwLock::new(wallet)));
    let backups = [
        "det-app.sqlite.platform-67d4ef3-backup-fixture.sqlite",
        "det-testnet.sqlite.platform-67d4ef3-backup-fixture.pending",
        "backups/auto/pre-migration-det-testnet-1-to-2-20260915T120001Z.db",
    ]
    .map(|name| ctx.data_dir().join(name));
    std::fs::create_dir_all(backups[2].parent().unwrap()).unwrap();
    for backup in &backups {
        std::fs::write(backup, b"old wallet history").unwrap();
    }
    ctx.remove_wallet(&seed_hash).unwrap();
    for backup in &backups {
        assert!(backup.exists(), "{}", backup.display());
    }
}

/// An upgrade-backup fixture next to `database`, last modified `days` ago.
fn aged_upgrade_backup(database: &std::path::Path, days: u64) -> std::path::PathBuf {
    named_aged_upgrade_backup(database, "aged", days)
}

/// A newer backup of `database`: retention always keeps the newest one, so it lets
/// the aged backup expire.
fn recent_upgrade_backup(database: &std::path::Path) -> std::path::PathBuf {
    named_aged_upgrade_backup(database, "recent", 1)
}

fn named_aged_upgrade_backup(
    database: &std::path::Path,
    suffix: &str,
    days: u64,
) -> std::path::PathBuf {
    let backup =
        crate::wallet_backend::platform_compatibility::bridge_backup_path(database, suffix);
    std::fs::write(&backup, b"old wallet history").unwrap();
    std::fs::File::options()
        .write(true)
        .open(&backup)
        .unwrap()
        .set_modified(
            std::time::SystemTime::now() - std::time::Duration::from_secs(days * 24 * 60 * 60),
        )
        .unwrap();
    backup
}

/// Wiring: once the wallet backend opens, expired upgrade backups of both databases go.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ensure_wallet_backend_prunes_expired_upgrade_backups() {
    let (ctx, sender, _tmp) = offline_testnet_context();
    let databases = [
        ctx.data_dir().join("det-app.sqlite"),
        crate::wallet_backend::wallet_database_path(ctx.data_dir(), Network::Testnet),
    ];
    let expired = databases
        .each_ref()
        .map(|database| aged_upgrade_backup(database, 120));
    let newest = databases
        .each_ref()
        .map(|database| recent_upgrade_backup(database));

    ctx.ensure_wallet_backend(sender)
        .await
        .expect("ensure_wallet_backend should succeed offline");

    for backup in &expired {
        assert!(!backup.exists(), "{} must expire", backup.display());
    }
    for backup in &newest {
        assert!(
            backup.exists(),
            "{} is the newest and stays",
            backup.display()
        );
    }
    ctx.wallet_backend().unwrap().shutdown().await;
}

/// A wallet database that fails to open may still need its snapshot, so nothing is pruned.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failed_wallet_open_keeps_expired_upgrade_backups() {
    let (ctx, sender, _tmp) = offline_testnet_context();
    let wallet_db = crate::wallet_backend::wallet_database_path(ctx.data_dir(), Network::Testnet);
    std::fs::create_dir_all(wallet_db.parent().unwrap()).unwrap();
    std::fs::write(&wallet_db, b"not a sqlite database").unwrap();
    let expired = [
        aged_upgrade_backup(&ctx.data_dir().join("det-app.sqlite"), 120),
        aged_upgrade_backup(&wallet_db, 120),
    ];

    ctx.ensure_wallet_backend(sender)
        .await
        .expect_err("a corrupt wallet database must not open");

    for backup in &expired {
        assert!(backup.exists(), "{} must be kept", backup.display());
    }
}

/// Saving a policy always persists it, but prunes only once the wallet backend has
/// opened this network's databases; the result reports what was deleted.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn update_backup_retention_prunes_only_after_wallet_backend_opens() {
    use crate::backend_task::BackendTaskSuccessResult;
    use crate::model::backup_retention::BackupRetention;

    let (ctx, sender, _tmp) = offline_testnet_context();
    let backup = aged_upgrade_backup(&ctx.data_dir().join("det-app.sqlite"), 60);
    recent_upgrade_backup(&ctx.data_dir().join("det-app.sqlite"));
    let saved = |result| match result {
        Ok(BackendTaskSuccessResult::UpdatedBackupRetention {
            retention,
            deleted,
            cleanup_failure,
        }) => (retention, deleted, cleanup_failure.is_some()),
        other => panic!("unexpected result: {other:?}"),
    };

    let strict = BackupRetention::DeleteAfterDays(30);
    assert_eq!(
        saved(ctx.handle_update_backup_retention(strict)),
        (strict, 0, false)
    );
    assert_eq!(ctx.backup_retention().unwrap(), strict);
    assert!(
        backup.exists(),
        "no pruning before the wallet backend opens"
    );

    ctx.handle_update_backup_retention(BackupRetention::KeepForever)
        .unwrap();
    ctx.ensure_wallet_backend(sender)
        .await
        .expect("ensure_wallet_backend should succeed offline");
    assert!(backup.exists(), "keep-forever deletes nothing at startup");

    assert_eq!(
        saved(ctx.handle_update_backup_retention(strict)),
        (strict, 1, false)
    );
    assert!(!backup.exists());
    ctx.wallet_backend().unwrap().shutdown().await;
}

/// Where the user searches a wallet for identities again.
const IDENTITY_SEARCH_ROUTE: &str =
    "Identities > Add > Load an existing identity > From my wallet > Search Wallet for Identities";

/// A registered, locked password-protected wallet named "Savings" on a wired
/// offline backend, with no session-cached seed.
async fn context_with_locked_protected_wallet(
    seed: [u8; 64],
    password: &str,
    prompt: Option<Arc<dyn crate::wallet_backend::SecretPrompt>>,
) -> (
    Arc<AppContext>,
    tempfile::TempDir,
    WalletSeedHash,
    Arc<RwLock<Wallet>>,
) {
    let (ctx, sender, tmp) = offline_testnet_context();
    if let Some(prompt) = prompt {
        // The backend captures this host when it constructs SecretAccess.
        ctx.install_secret_prompt(prompt);
    }
    let wallet = Wallet::new_from_seed(
        seed,
        Network::Testnet,
        Some("Savings".to_string()),
        Some(&Secret::new(password)),
    )
    .expect("build protected wallet");
    let (seed_hash, wallet) = ctx
        .register_wallet(wallet, &seed, WalletOrigin::Imported)
        .expect("register protected wallet");
    wallet.write_recover().wallet_seed.close();
    ctx.ensure_wallet_backend(sender)
        .await
        .expect("ensure_wallet_backend should succeed offline");
    ctx.handle_wallet_locked(&wallet);
    ctx.sdk.store(Arc::new(dash_sdk::Sdk::new_mock()));
    (ctx, tmp, seed_hash, wallet)
}

#[test]
fn only_an_operation_scoped_unlock_before_readiness_gets_a_search_notice() {
    use super::unlock::unlock_discovery_notice;
    use crate::model::identity_discovery::DiscoveryReadiness;

    for readiness in [
        DiscoveryReadiness::Ready,
        DiscoveryReadiness::Syncing,
        DiscoveryReadiness::SyncStopped,
    ] {
        for retention in [
            WalletUnlockRetention::UntilAppClose,
            WalletUnlockRetention::UntilStorageUpdateComplete,
        ] {
            assert_eq!(
                unlock_discovery_notice(retention, readiness, "Savings"),
                None,
                "{retention:?} leaves the seed to a later search, so it needs no notice",
            );
        }
    }
    assert_eq!(
        unlock_discovery_notice(
            WalletUnlockRetention::OperationOnly,
            DiscoveryReadiness::Ready,
            "Savings"
        ),
        None,
        "a ready network searches during the unlock itself",
    );

    let syncing = unlock_discovery_notice(
        WalletUnlockRetention::OperationOnly,
        DiscoveryReadiness::Syncing,
        "Savings",
    )
    .expect("an operation-scoped unlock while syncing must explain the skipped search");
    assert!(syncing.contains("“Savings”"), "{syncing}");
    assert!(
        syncing.contains("Connect to the wallet's network if needed"),
        "{syncing}"
    );
    assert!(syncing.contains("Once sync finishes"), "{syncing}");
    let stopped = unlock_discovery_notice(
        WalletUnlockRetention::OperationOnly,
        DiscoveryReadiness::SyncStopped,
        "Savings",
    )
    .expect("an operation-scoped unlock while sync is stopped must explain the skipped search");
    assert!(stopped.contains("“Savings”"), "{stopped}");
    assert!(
        stopped.contains("Make sure you are connected to the wallet's network"),
        "{stopped}"
    );
    assert!(stopped.contains("Once sync finishes"), "{stopped}");
    for text in [&syncing, &stopped] {
        assert!(text.contains(IDENTITY_SEARCH_ROUTE), "{text}");
        assert!(!text.contains("minute"), "no time promise: {text}");
    }
}

/// D37: an unlock for one operation forgets the seed when its own work ends,
/// so a search it cannot run yet is never made up by the later sweep. The
/// user must hear that right away; other retentions keep the seed for the
/// sweep, and a storage update unlock is no request to search.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_operation_scoped_unlock_before_readiness_tells_the_user_at_once() {
    let password = "correct-wallet-password";
    let (ctx, _tmp, seed_hash, wallet) =
        context_with_locked_protected_wallet(crate::test_support::keys::seed(), password, None)
            .await;
    ctx.connection_status().set_spv_status(SpvStatus::Syncing);
    let notices = || search_notices(&ctx);

    for retention in [
        WalletUnlockRetention::UntilStorageUpdateComplete,
        WalletUnlockRetention::UntilAppClose,
    ] {
        wallet
            .write_recover()
            .wallet_seed
            .open(password)
            .expect("the correct password opens the wallet");
        ctx.handle_wallet_unlocked(&wallet, password, retention)
            .expect("the correct password must unlock the wallet");
        assert!(
            notices().is_empty(),
            "{retention:?} must not raise the notice"
        );
        ctx.handle_wallet_locked(&wallet);
        wallet.write_recover().wallet_seed.close();
    }

    wallet
        .write_recover()
        .wallet_seed
        .open(password)
        .expect("the correct password opens the wallet");
    ctx.handle_wallet_unlocked(&wallet, password, WalletUnlockRetention::OperationOnly)
        .expect("the correct password must unlock the wallet");
    let shown = notices();
    assert_eq!(shown.len(), 1, "exactly one notice: {shown:?}");
    assert!(
        shown[0].starts_with("Identities in wallet “Savings” cannot be searched yet."),
        "{}",
        shown[0]
    );
    assert!(shown[0].contains(IDENTITY_SEARCH_ROUTE), "{}", shown[0]);

    ctx.clear_wallet_search_notices();
    assert!(
        notices().is_empty(),
        "leaving the network removes its notices"
    );
    ctx.handle_wallet_unlocked(&wallet, password, WalletUnlockRetention::OperationOnly)
        .expect("the correct password must unlock the wallet");
    assert_eq!(notices().len(), 1, "a new unlock raises the notice again");
    ctx.remove_wallet(&seed_hash).expect("remove the wallet");
    assert!(
        notices().is_empty(),
        "removing the wallet removes its notice"
    );

    ctx.wallet_backend()
        .expect("backend wired")
        .shutdown()
        .await;
}

/// The "cannot be searched" notices currently shown.
fn search_notices(ctx: &Arc<AppContext>) -> Vec<String> {
    crate::ui::components::message_banner::global_banner_texts(ctx.egui_ctx())
        .into_iter()
        .filter(|text| text.contains("cannot be searched"))
        .collect()
}

/// A mock SDK answering every lookup of a first discovery window over `wallet`
/// with "no identity", so a full pass completes offline.
async fn sdk_finding_no_wallet_identities(seed: &[u8; 64], wallet: &Wallet) -> dash_sdk::Sdk {
    use dash_sdk::dpp::identity::Identity;
    use dash_sdk::platform::types::identity::NonUniquePublicKeyHashQuery;

    // The scan probes this many auth keys per identity index.
    const AUTH_KEY_LOOKUP_WINDOW: u32 = 12;
    let mut queries = Vec::new();
    for identity_index in 0..crate::model::identity_discovery::IDENTITY_GAP_LIMIT {
        for key_index in 0..AUTH_KEY_LOOKUP_WINDOW {
            let key = wallet
                .identity_authentication_ecdsa_public_key_from_seed(
                    seed,
                    Network::Testnet,
                    identity_index,
                    key_index,
                )
                .expect("derive an identity auth key");
            queries.push(NonUniquePublicKeyHashQuery {
                key_hash: key.pubkey_hash().into(),
                after: None,
            });
        }
    }
    let mut sdk = dash_sdk::Sdk::new_mock();
    for query in queries {
        sdk.mock()
            .expect_fetch(query, None::<Identity>)
            .await
            .expect("register the lookup");
    }
    sdk
}

/// The notice an unlock raised before sync must go once the wallet is in fact
/// searched later, not linger next to the search's results.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_search_notice_goes_once_the_wallet_is_searched_after_sync() {
    let password = "correct-wallet-password";
    let seed = crate::test_support::keys::seed();
    let (ctx, _tmp, seed_hash, wallet) =
        context_with_locked_protected_wallet(seed, password, None).await;
    let snapshot = wallet.read_recover().clone();
    ctx.sdk.store(Arc::new(
        sdk_finding_no_wallet_identities(&seed, &snapshot).await,
    ));
    ctx.connection_status().set_spv_status(SpvStatus::Syncing);
    let backend = ctx.wallet_backend().expect("backend wired");

    unlock_for_one_operation_before_sync(&ctx, &seed_hash, &wallet, password).await;

    backend.mark_quorum_keys_ready_for_test();
    ctx.handle_wallet_unlocked(&wallet, password, WalletUnlockRetention::UntilAppClose)
        .expect("the correct password must unlock the wallet");

    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(30);
    while !search_notices(&ctx).is_empty() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "a completed search must remove the notice: {:?}",
            search_notices(&ctx)
        );
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }

    backend.shutdown().await;
}

/// Unlock `wallet` for one operation while the network is not ready, then
/// wait until that unlock's own pass has ended, skipping the search and
/// forgetting the seed, with the notice still up.
async fn unlock_for_one_operation_before_sync(
    ctx: &Arc<AppContext>,
    seed_hash: &WalletSeedHash,
    wallet: &Arc<RwLock<Wallet>>,
    password: &str,
) {
    wallet
        .write_recover()
        .wallet_seed
        .open(password)
        .expect("the correct password opens the wallet");
    ctx.handle_wallet_unlocked(wallet, password, WalletUnlockRetention::OperationOnly)
        .expect("the correct password must unlock the wallet");
    assert_eq!(search_notices(ctx).len(), 1, "precondition: notice shown");
    // The pass ends by releasing its claim on the seed, which forgets it.
    let secrets = ctx.wallet_backend().expect("backend wired").secret_access();
    let scope = crate::wallet_backend::SecretScope::HdSeed {
        seed_hash: *seed_hash,
    };
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(30);
    while secrets.can_resolve_without_prompt(&scope) {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the unlock's own pass never ended"
        );
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert_eq!(
        search_notices(ctx).len(),
        1,
        "a skipped search leaves the notice up"
    );
}

/// An explicit search the network can answer is the retry the notice asks
/// for, in either search mode and whatever its outcome, so it removes the
/// notice; a search refused because the network is not ready keeps it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_admitted_explicit_search_removes_the_notice_and_a_refused_one_keeps_it() {
    use crate::backend_task::identity::IdentityTask;
    use crate::wallet_backend::secret_prompt::test_support::{ScriptedAnswer, TestPrompt};

    let password = "correct-wallet-password";
    for specific_index in [true, false] {
        let prompt = Arc::new(TestPrompt::new((0..128).map(|_| ScriptedAnswer::Cancel)));
        let (ctx, _tmp, seed_hash, wallet) = context_with_locked_protected_wallet(
            crate::test_support::keys::seed(),
            password,
            Some(prompt.clone()),
        )
        .await;
        ctx.connection_status().set_spv_status(SpvStatus::Syncing);
        unlock_for_one_operation_before_sync(&ctx, &seed_hash, &wallet, password).await;
        let (tx, _rx) = tokio::sync::mpsc::channel::<TaskResult>(256);
        let sender = SenderAsync::new(tx, ctx.egui_ctx().clone());
        let task = || {
            if specific_index {
                IdentityTask::SearchIdentityFromWallet(Arc::clone(&wallet).into(), 0)
            } else {
                IdentityTask::SearchIdentitiesUpToIndex(Arc::clone(&wallet).into(), 5)
            }
        };

        let refused = ctx
            .run_identity_task(task(), &ctx.sdk(), sender.clone())
            .await;
        assert!(
            matches!(refused, Err(TaskError::WalletIdentityDiscoveryNotReady)),
            "{refused:?}"
        );
        assert_eq!(prompt.ask_count(), 0, "refusal must precede any prompt");
        assert_eq!(
            search_notices(&ctx).len(),
            1,
            "a search refused for readiness keeps the notice (specific index: {specific_index})"
        );

        ctx.wallet_backend()
            .expect("backend wired")
            .mark_quorum_keys_ready_for_test();
        let error = ctx
            .run_identity_task(task(), &ctx.sdk(), sender)
            .await
            .expect_err("the user cancelled the first password prompt");
        assert_eq!(prompt.ask_count(), 1, "cancelling must end the search");
        if specific_index {
            assert!(
                matches!(error, TaskError::SecretPromptCancelled),
                "{error:?}"
            );
        } else {
            assert!(
                matches!(
                    error,
                    TaskError::WalletIdentityDiscoveryCancelled {
                        stored: 0,
                        unconfirmed_saves: false,
                    }
                ),
                "{error:?}"
            );
            assert_eq!(
                error.to_string(),
                "Wallet identity search was cancelled. No identities were saved. Search again when you are ready.",
            );
        }
        assert!(
            search_notices(&ctx).is_empty(),
            "an admitted search removes the notice (specific index: {specific_index})"
        );

        ctx.wallet_backend()
            .expect("backend wired")
            .shutdown()
            .await;
    }
}

/// An explicit search the network cannot verify yet is refused before it
/// prompts or looks anything up, with recovery advice valid after a switch.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_explicit_wallet_identity_search_before_readiness_is_refused_before_any_lookup() {
    use crate::backend_task::identity::IdentityTask;

    let (ctx, _tmp, seed_hash, wallet) =
        context_with_imported_wallet(crate::test_support::keys::seed()).await;
    let (tx, _rx) = tokio::sync::mpsc::channel::<TaskResult>(32);
    let sender = SenderAsync::new(tx, ctx.egui_ctx().clone());
    let search = |task: IdentityTask| {
        let ctx = Arc::clone(&ctx);
        let sender = sender.clone();
        async move { ctx.run_identity_task(task, &ctx.sdk(), sender).await }
    };

    for (status, refusal) in [
        (
            SpvStatus::Syncing,
            "Identities in this wallet cannot be searched yet. Connect to the wallet's network if needed, then search again once sync finishes.",
        ),
        (
            SpvStatus::Stopped,
            "Identities in this wallet cannot be searched yet. Make sure you are connected to the wallet's network, then search again once sync finishes.",
        ),
    ] {
        ctx.connection_status().set_spv_status(status);
        for task in [
            IdentityTask::SearchIdentitiesUpToIndex(Arc::clone(&wallet).into(), 5),
            IdentityTask::SearchIdentityFromWallet(Arc::clone(&wallet).into(), 0),
        ] {
            let error = search(task)
                .await
                .expect_err("a search the network cannot verify must not succeed");
            assert_eq!(error.to_string(), refusal, "{status:?}: {error:?}");
        }
    }
    assert!(
        !identity_lookups_started(&ctx, &seed_hash),
        "a refused search must not derive lookup keys"
    );
    assert!(matches!(
        search(IdentityTask::SearchIdentityFromWallet(wallet.into(), 0)).await,
        Err(TaskError::WalletIdentityDiscoverySyncStopped)
    ));

    ctx.wallet_backend()
        .expect("backend wired")
        .shutdown()
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancelled_discovery_reports_saved_identity_and_stops_after_the_matching_key() {
    let error = cancel_discovery_after_saving_an_identity(false).await;
    assert!(
        matches!(
            error,
            TaskError::WalletIdentityDiscoveryCancelled {
                stored: 1,
                unconfirmed_saves: false,
            }
        ),
        "{error:?}"
    );
    assert_eq!(
        error.to_string(),
        "Wallet identity search was cancelled. One identity was saved. Search again when you are ready.",
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancelled_discovery_reports_an_unconfirmed_save() {
    let error = cancel_discovery_after_saving_an_identity(true).await;
    assert!(
        matches!(
            error,
            TaskError::WalletIdentityDiscoveryCancelled {
                stored: 0,
                unconfirmed_saves: true,
            }
        ),
        "{error:?}"
    );
    assert_eq!(
        error.to_string(),
        "Wallet identity search was cancelled. A save could not be confirmed. Check your identities before searching again.",
    );
}

async fn cancel_discovery_after_saving_an_identity(fail_balance_watermark: bool) -> TaskError {
    use crate::backend_task::identity::IdentityTask;
    use crate::model::derived_identity_key::recovery_scan_bound;
    use crate::wallet_backend::secret_prompt::test_support::{ScriptedAnswer, TestPrompt};
    use dash_sdk::platform::types::identity::NonUniquePublicKeyHashQuery;
    use dash_sdk::platform::{Identifier, Identity};

    let seed = crate::test_support::keys::seed();
    let password = rand::random::<u128>().to_string();
    let prompt = Arc::new(TestPrompt::new((0..128).map(|_| ScriptedAnswer::Cancel)));
    let (ctx, _tmp, seed_hash, wallet) =
        context_with_locked_protected_wallet(seed, &password, Some(prompt.clone())).await;
    let backend = ctx.wallet_backend().expect("backend wired");
    let cache = backend.auth_pubkey_cache();
    let mut sdk = dash_sdk::Sdk::new_mock();
    let saved_id = Identifier::from([41; 32]);
    let cancelled_id = Identifier::from([42; 32]);

    // Warm the first identity's full key map, but only the next identity's
    // lookup key. Its match prompts when the scan tries to build the key map.
    for (index, id, cached_key_count) in [
        (0, saved_id, recovery_scan_bound(0) + 1),
        (1, cancelled_id, 1),
    ] {
        for key_index in 0..cached_key_count {
            let key = wallet
                .read_recover()
                .identity_authentication_ecdsa_public_key_from_seed(
                    &seed,
                    Network::Testnet,
                    index,
                    key_index,
                )
                .expect("derive wallet auth key");
            cache
                .update(Network::Testnet, &seed_hash, |cache| {
                    cache.insert(Network::Testnet, index, key_index, &key);
                })
                .expect("cache public key");
            if key_index == 0 {
                let identity = Identity::create_basic_identity(id, ctx.platform_version())
                    .expect("basic identity");
                let query = NonUniquePublicKeyHashQuery {
                    key_hash: key.pubkey_hash().into(),
                    after: None,
                };
                sdk.mock()
                    .expect_fetch(query, Some(identity))
                    .await
                    .expect("mock identity lookup");
            }
        }
    }
    ctx.sdk.store(Arc::new(sdk));
    backend.mark_quorum_keys_ready_for_test();
    if fail_balance_watermark {
        // The identity record is already saved when the separate watermark write fails.
        let store = ctx.det_kv().expect("kv handle").failing_store();
        store.fail_next_puts_containing("det:identity_balance_watermark:v1", 1);
        ctx.set_det_kv_override_for_test(crate::wallet_backend::DetKv::from_store(store));
    }

    let (tx, _rx) = tokio::sync::mpsc::channel(32);
    let sender = SenderAsync::new(tx, ctx.egui_ctx().clone());
    let task = IdentityTask::SearchIdentitiesUpToIndex(Arc::clone(&wallet).into(), 0);
    let error = ctx
        .run_identity_task(task, &ctx.sdk(), sender)
        .await
        .expect_err("cancellation ends an incomplete search");
    assert!(
        ctx.get_identity_by_id(&saved_id)
            .expect("read saved identity")
            .is_some()
    );
    assert!(
        ctx.get_identity_by_id(&cancelled_id)
            .expect("read cancelled identity")
            .is_none()
    );
    assert_eq!(
        prompt.ask_count(),
        1,
        "no later index may prompt after cancel"
    );
    backend.shutdown().await;
    error
}

/// A pass whose lookups failed has not shown the wallet holds no identities,
/// so it must not end with a clean, empty result.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_scan_whose_lookups_fail_does_not_report_a_clean_result() {
    use crate::model::identity_discovery::DiscoveryIntent;

    let (ctx, _tmp, _seed_hash, wallet) =
        context_with_imported_wallet(crate::test_support::keys::seed()).await;

    let outcome = ctx
        .discover_identities_gap_limited(&wallet, 0, true, DiscoveryIntent::UserRequested, None)
        .await;

    assert!(
        outcome.is_err(),
        "failed lookups must surface instead of an empty summary: {outcome:?}"
    );
    ctx.wallet_backend()
        .expect("backend wired")
        .shutdown()
        .await;
}

/// A background pass that cannot search a wallet without its password has not
/// searched it, so it reports that rather than an empty, completed pass.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_scan_that_skips_a_wallet_needing_unlock_says_so() {
    use crate::model::identity_discovery::DiscoveryIntent;

    let password = "correct-wallet-password";
    let (ctx, _tmp, seed_hash, wallet) =
        context_with_locked_protected_wallet(crate::test_support::keys::seed(), password, None)
            .await;
    ctx.connection_status().set_spv_status(SpvStatus::Syncing);
    unlock_for_one_operation_before_sync(&ctx, &seed_hash, &wallet, password).await;
    ctx.wallet_backend()
        .expect("backend wired")
        .mark_quorum_keys_ready_for_test();

    let outcome = ctx
        .discover_identities_gap_limited(&wallet, 0, false, DiscoveryIntent::Automatic, None)
        .await;

    assert!(
        matches!(outcome, Err(TaskError::AuthKeyUnlockRequired)),
        "a skipped wallet must be reported as needing unlock: {outcome:?}"
    );
    assert_eq!(
        search_notices(&ctx).len(),
        1,
        "a pass that skipped the wallet has not searched it, so the notice stays"
    );
    ctx.wallet_backend()
        .expect("backend wired")
        .shutdown()
        .await;
}

/// Clearing the network's data removes every wallet, so no notice may keep
/// naming one, even when part of the clear fails.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn clearing_the_network_database_removes_search_notices() {
    let password = "correct-wallet-password";
    for partial_failure in [false, true] {
        let (ctx, _tmp, seed_hash, wallet) =
            context_with_locked_protected_wallet(crate::test_support::keys::seed(), password, None)
                .await;
        ctx.connection_status().set_spv_status(SpvStatus::Syncing);
        unlock_for_one_operation_before_sync(&ctx, &seed_hash, &wallet, password).await;
        let backend = ctx.wallet_backend().expect("backend wired");
        backend.set_forget_wallet_local_state_test_failure(partial_failure);

        let result = ctx.clear_network_database().await;

        assert_eq!(
            result.is_err(),
            partial_failure,
            "only the forced failure makes the clear incomplete: {result:?}"
        );
        assert!(
            search_notices(&ctx).is_empty(),
            "a cleared network keeps no notice (partial failure: {partial_failure})"
        );
        backend.shutdown().await;
    }
}

mod deletion_sentinel;
