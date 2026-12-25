//! Dispatch backend tasks from MCP tool handlers.

use crate::backend_task::error::TaskError;
use crate::backend_task::{BackendTask, BackendTaskSuccessResult, TaskResult};
use crate::context::AppContext;
use crate::utils::egui_mpsc::SenderAsync;
use std::sync::Arc;

/// Run `request` as a task the manager joins at shutdown, and return what it returns.
async fn run_tracked_dispatch<T, Fut>(
    task_manager: Arc<crate::utils::tasks::TaskManager>,
    request: Fut,
) -> Result<T, TaskError>
where
    T: Send + 'static,
    Fut: std::future::Future<Output = T> + Send + 'static,
{
    let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
    let reply = Arc::new(std::sync::Mutex::new(Some(reply_tx)));
    let task_reply = Arc::clone(&reply);
    let join_reply = Arc::clone(&reply);
    let registration = task_manager.spawn_request_sync(
        "mcp_backend_task",
        async move {
            let result = request.await;
            if let Some(reply) = task_reply
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .take()
            {
                let _ = reply.send(Ok(result));
            }
        },
        move |join_result| async move {
            if let Err(source) = join_result
                && let Some(reply) = join_reply
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .take()
            {
                let _ = reply.send(Err(TaskError::BackendTaskFailed {
                    source: source.into(),
                }));
            }
        },
    );
    if registration.is_err() {
        return Err(TaskError::TaskManagerShuttingDown);
    }
    drop(reply);

    reply_rx
        .await
        .unwrap_or(Err(TaskError::TaskManagerShuttingDown))
}

/// Run a single backend task and return its result.
///
/// `run_backend_task` reports cache changes to the context's frame loop as it
/// runs ([`AppContext::frame_loop_sender`]): the GUI's when the server is
/// embedded in it, so its screens re-read what the task changed; a sink in a
/// headless process. Progress and other results stay off it (see
/// [`task_reporter`]). The wallet backend a task may wire keeps the frame-loop
/// sender for the life of the context, so it is never one made for a request.
/// The outcome is the result returned by the async call alone.
///
/// Runs as a spawned task the `TaskManager` joins at shutdown, on a thread
/// of the blocking pool, as `AppState::handle_backend_task` does, behind
/// the same shutdown barrier.
pub(crate) async fn dispatch_task(
    app_context: &Arc<AppContext>,
    task: BackendTask,
) -> Result<BackendTaskSuccessResult, TaskError> {
    dispatch_task_with(app_context, task, std::future::ready).await
}

/// Run a backend task and keep its lifecycle tail inside the shutdown barrier.
pub(crate) async fn dispatch_task_with<T, F, Fut>(
    app_context: &Arc<AppContext>,
    task: BackendTask,
    lifecycle_tail: F,
) -> Result<T, TaskError>
where
    T: Send + 'static,
    F: FnOnce(BackendTaskSuccessResult) -> Fut + Send + 'static,
    Fut: std::future::Future<Output = T> + Send,
{
    let app_context = app_context.clone();
    run_tracked_dispatch(app_context.subtasks.clone(), async move {
        let sender = task_reporter(&app_context);
        let result = Box::pin(app_context.run_backend_task(task, sender)).await?;
        Ok(lifecycle_tail(result).await)
    })
    .await?
}

/// The sender a requested task reports through. Its results are the
/// requester's, returned by the call, so the frame loop hears only that cached
/// data changed: a GUI hosting the server shows no progress or failure of a
/// request its user did not start. What keeps a sender for good (a context's
/// frame loop, its wallet backend, a network switch's context registration)
/// takes [`SenderAsync::unfiltered`].
fn task_reporter(app_context: &Arc<AppContext>) -> SenderAsync<TaskResult> {
    app_context
        .frame_loop_sender()
        .keeping_only(|report| matches!(report, TaskResult::CacheUpdated(_) | TaskResult::Repaint))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::utils::tasks::{TaskManager, TaskShutdownOutcome};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn a_dispatched_request_waiting_synchronously_leaves_the_async_worker_free() {
        let task_manager = Arc::new(TaskManager::new());
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let (served_tx, served_rx) = std::sync::mpsc::channel::<()>();
        let dispatch = tokio::spawn(run_tracked_dispatch(task_manager, async move {
            started_tx.send(()).unwrap();
            let _ = release_rx.recv();
            7
        }));
        started_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("the request started");
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(10)).await;
            let _ = served_tx.send(());
        });
        let served = served_rx.recv_timeout(Duration::from_secs(5));
        release_tx.send(()).unwrap();
        assert_eq!(dispatch.await.unwrap().unwrap(), 7);
        served.expect("the only worker stayed free for another task and its timer");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn shutdown_waits_for_in_flight_mcp_dispatch() {
        let task_manager = Arc::new(TaskManager::new());
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        let dispatch_manager = Arc::clone(&task_manager);
        let dispatch = tokio::spawn(async move {
            run_tracked_dispatch(dispatch_manager, async move {
                started_tx.send(()).expect("report dispatch start");
                release_rx.await.expect("wait for dispatch release");
                42
            })
            .await
        });
        started_rx.await.expect("dispatch started");

        let mut shutdown = task_manager.shutdown_async();
        let shutdown_stayed_pending =
            tokio::time::timeout(Duration::from_millis(50), &mut shutdown)
                .await
                .is_err();

        release_tx.send(()).expect("release dispatch");
        assert_eq!(
            dispatch.await.expect("dispatch task").expect("dispatch"),
            42
        );
        assert!(
            shutdown_stayed_pending,
            "shutdown must remain pending while MCP dispatch is running"
        );
        assert_eq!(
            shutdown.await.expect("shutdown outcome"),
            TaskShutdownOutcome::Complete
        );
    }

    /// A headless MCP process has no frame loop, yet a task still reports
    /// cache changes to one as it runs. Those reports go to the context's
    /// sink, and the task keeps its result instead of failing on a channel
    /// nobody reads.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_task_reporting_cache_changes_keeps_its_result_under_mcp() {
        use crate::backend_task::identity::IdentityTask;
        let temp_dir = tempfile::tempdir().expect("tempdir");
        let app_context = crate::context::test_support::test_app_context(temp_dir.path());
        let result = dispatch_task(
            &app_context,
            BackendTask::IdentityTask(IdentityTask::RefreshLoadedIdentitiesOwnedDPNSNames),
        )
        .await;
        assert!(
            matches!(
                result,
                Ok(BackendTaskSuccessResult::RefreshedOwnedDpnsNames)
            ),
            "{result:?}"
        );
        app_context
            .wallet_backend()
            .expect("the first wallet-touching task wires the backend")
            .shutdown()
            .await;
    }

    /// With the server embedded in the GUI, a request's reports go to the
    /// GUI's frame loop, and the wallet backend the request wires reports
    /// there for good: never to a sender made for the request.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_dispatch_reports_to_the_installed_frame_loop_and_wires_the_backend_on_it() {
        use crate::backend_task::identity::IdentityTask;
        use crate::backend_task::{CacheDomain, CacheUpdate};
        let temp_dir = tempfile::tempdir().expect("tempdir");
        let app_context = crate::context::test_support::test_app_context(temp_dir.path());
        let (tx, mut frame_loop) = tokio::sync::mpsc::channel::<TaskResult>(32);
        app_context.install_frame_loop(crate::utils::egui_mpsc::SenderAsync::new(
            tx,
            app_context.egui_ctx().clone(),
        ));

        let result = dispatch_task(
            &app_context,
            BackendTask::IdentityTask(IdentityTask::RefreshLoadedIdentitiesOwnedDPNSNames),
        )
        .await;
        assert!(
            matches!(
                result,
                Ok(BackendTaskSuccessResult::RefreshedOwnedDpnsNames)
            ),
            "{result:?}"
        );
        let expected = CacheUpdate {
            network: app_context.network,
            domain: CacheDomain::Identities,
        };
        assert!(
            std::iter::from_fn(|| frame_loop.try_recv().ok()).any(
                |report| matches!(report, TaskResult::CacheUpdated(update) if update == expected)
            ),
            "the task's cache notification reaches the installed frame loop"
        );
        let backend = app_context
            .wallet_backend()
            .expect("the first wallet-touching task wires the backend");
        backend
            .frame_loop_for_test()
            .send(TaskResult::Repaint)
            .await
            .expect("the backend reports to the installed frame loop");
        assert!(matches!(frame_loop.try_recv(), Ok(TaskResult::Repaint)));
        backend.shutdown().await;
    }

    /// A request's own results are returned by the call, so the frame loop of
    /// a GUI hosting the server hears only that cached data changed: no
    /// screen or banner shows progress or failures of a request the GUI user
    /// did not start. The wallet backend a request wires still reports every
    /// result there, for the life of the context.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_request_tells_the_frame_loop_only_that_cached_data_changed() {
        use crate::backend_task::identity::IdentityTask;
        use crate::backend_task::{BackendTaskContext, CacheDomain, CacheUpdate};
        let temp_dir = tempfile::tempdir().expect("tempdir");
        let app_context = crate::context::test_support::test_app_context(temp_dir.path());
        let (tx, mut frame_loop) = tokio::sync::mpsc::channel::<TaskResult>(32);
        app_context.install_frame_loop(SenderAsync::new(tx, app_context.egui_ctx().clone()));
        let progress = || TaskResult::Success {
            context: BackendTaskContext::Unknown,
            result: Box::new(BackendTaskSuccessResult::Progress {
                message: "Searching wallet identity index 1 of about 2.".to_owned(),
                current: 1,
                total: 2,
            }),
        };
        let mut drain = || std::iter::from_fn(|| frame_loop.try_recv().ok()).collect::<Vec<_>>();
        // The wired backend may report on its own; only these reports count.
        let is_progress = |report: &TaskResult| {
            matches!(report, TaskResult::Success { result, .. }
                if matches!(**result, BackendTaskSuccessResult::Progress { .. }))
        };

        // The first wallet-touching request wires the backend.
        let result = dispatch_task(
            &app_context,
            BackendTask::IdentityTask(IdentityTask::RefreshLoadedIdentitiesOwnedDPNSNames),
        )
        .await;
        assert!(
            matches!(
                result,
                Ok(BackendTaskSuccessResult::RefreshedOwnedDpnsNames)
            ),
            "{result:?}"
        );
        drain();
        let backend = app_context
            .wallet_backend()
            .expect("the request wires the backend");
        backend
            .frame_loop_for_test()
            .send(progress())
            .await
            .expect("the backend reports");
        assert!(
            drain().iter().any(is_progress),
            "the backend a request wires reports every result to the frame loop"
        );

        let reporter = task_reporter(&app_context);
        let update = CacheUpdate {
            network: app_context.network,
            domain: CacheDomain::Identities,
        };
        reporter
            .send(progress())
            .await
            .expect("progress is accepted");
        reporter
            .send(TaskResult::Error {
                context: BackendTaskContext::Unknown,
                error: TaskError::TaskManagerShuttingDown,
            })
            .await
            .expect("a failure is accepted");
        reporter
            .send(TaskResult::CacheUpdated(update))
            .await
            .expect("a cache change is accepted");
        let reports = drain();
        assert!(!reports.iter().any(is_progress), "{reports:?}");
        assert!(
            !reports
                .iter()
                .any(|report| matches!(report, TaskResult::Error { .. })),
            "{reports:?}"
        );
        assert!(
            reports
                .iter()
                .any(|report| matches!(report, TaskResult::CacheUpdated(u) if *u == update)),
            "{reports:?}"
        );

        backend.shutdown().await;
    }

    /// A dispatched task reports through the request's filtered sender: what
    /// it sends while running stays off the GUI's frame loop, and its result
    /// reaches the caller.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_dispatched_tasks_own_reports_stay_off_the_frame_loop() {
        use crate::backend_task::contested_names::ContestedResourceTask;
        use dash_sdk::dpp::data_contract::accessors::v0::DataContractV0Getters;
        use dash_sdk::dpp::data_contract::document_type::accessors::DocumentTypeV0Getters;
        use dash_sdk::drive::query::vote_polls_by_document_type_query::VotePollsByDocumentTypeQuery;
        use dash_sdk::platform::Identifier;
        use dash_sdk::query_types::{ContestedResource, ContestedResources};
        let temp_dir = tempfile::tempdir().expect("tempdir");
        // Wired before the frame loop is installed, so the backend's own
        // reports go elsewhere and only the task's reach the frame loop.
        let app_context =
            crate::context::test_support::wired_test_app_context(temp_dir.path()).await;
        let mut sdk = dash_sdk::Sdk::new_mock();
        let dpns_contract = app_context.dpns_contract();
        let document_type = dpns_contract
            .document_type_for_name("domain")
            .expect("domain");
        sdk.mock()
            .expect_fetch_many::<Identifier, ContestedResource, _, ContestedResources>(
                VotePollsByDocumentTypeQuery {
                    contract_id: dpns_contract.id(),
                    document_type_name: document_type.name().to_owned(),
                    index_name: document_type
                        .find_contested_index()
                        .expect("contested index")
                        .name
                        .clone(),
                    start_at_value: None,
                    start_index_values: vec!["dash".into()],
                    end_index_values: vec![],
                    limit: Some(100),
                    order_ascending: true,
                },
                Some(ContestedResources::default()),
            )
            .await
            .expect("mock contests");
        app_context.sdk.store(Arc::new(sdk));
        let (tx, mut frame_loop) = tokio::sync::mpsc::channel::<TaskResult>(32);
        app_context.install_frame_loop(SenderAsync::new(tx, app_context.egui_ctx().clone()));

        // The task reports `RefreshedDpnsContests` while running and returns `None`.
        let result = dispatch_task(
            &app_context,
            BackendTask::ContestedResourceTask(ContestedResourceTask::QueryDPNSContests),
        )
        .await;

        assert!(
            matches!(result, Ok(BackendTaskSuccessResult::None)),
            "{result:?}"
        );
        let reports = std::iter::from_fn(|| frame_loop.try_recv().ok()).collect::<Vec<_>>();
        assert!(
            reports
                .iter()
                .all(|report| matches!(report, TaskResult::CacheUpdated(_) | TaskResult::Repaint)),
            "{reports:?}"
        );
        app_context
            .wallet_backend()
            .expect("wired backend")
            .shutdown()
            .await;
    }

    #[tokio::test]
    async fn dispatch_during_shutdown_is_rejected_without_running() {
        let task_manager = Arc::new(TaskManager::new());
        // Admission closes immediately, while joins for existing work are still accepted.
        let shutdown = task_manager.shutdown_async();
        let ran = Arc::new(AtomicBool::new(false));
        let task_ran = Arc::clone(&ran);

        let result = run_tracked_dispatch(task_manager, async move {
            task_ran.store(true, Ordering::Release);
        })
        .await;

        assert!(matches!(result, Err(TaskError::TaskManagerShuttingDown)));
        assert_eq!(
            shutdown.await.expect("shutdown outcome"),
            TaskShutdownOutcome::Complete
        );
        assert!(!ran.load(Ordering::Acquire));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn shutdown_waits_for_post_dispatch_lifecycle_tail() {
        let temp_dir = tempfile::tempdir().expect("tempdir");
        let app_context = crate::context::test_support::test_app_context(temp_dir.path());
        let task_manager = Arc::clone(&app_context.subtasks);
        let dispatch_context = Arc::clone(&app_context);
        let (tail_started_tx, tail_started_rx) = tokio::sync::oneshot::channel();
        let (release_tail_tx, release_tail_rx) = tokio::sync::oneshot::channel();
        let dispatch = tokio::spawn(async move {
            dispatch_task_with(
                &dispatch_context,
                BackendTask::None,
                move |result| async move {
                    let _ = tail_started_tx.send(());
                    let _ = release_tail_rx.await;
                    result
                },
            )
            .await
        });
        tail_started_rx.await.expect("lifecycle tail started");

        let mut shutdown = task_manager.shutdown_async();
        let shutdown_stayed_pending =
            tokio::time::timeout(Duration::from_millis(50), &mut shutdown)
                .await
                .is_err();

        release_tail_tx.send(()).expect("release lifecycle tail");
        assert!(matches!(
            dispatch.await.expect("dispatch task").expect("dispatch"),
            BackendTaskSuccessResult::None
        ));
        assert!(
            shutdown_stayed_pending,
            "shutdown must remain pending until post-dispatch lifecycle work finishes"
        );
        assert_eq!(
            shutdown.await.expect("shutdown outcome"),
            TaskShutdownOutcome::Complete
        );
    }
}
