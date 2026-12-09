//! Refresh token balances from upstream.
//!
//! Balances are owned by the upstream `IdentitySyncManager`: DET registers
//! each local identity's watched-token list, forces a sync pass, then
//! republishes the lock-free balance snapshot the My Tokens screen reads. DET
//! no longer fetches or caches balances itself.
//!
//! A watch set is the local token registry minus the `(identity, token)` pairs
//! the user stopped tracking. Upstream holds the watch set in memory only, so
//! the dismissals are persisted DET-side and re-applied on every refresh.

use crate::backend_task::BackendTaskSuccessResult;
use crate::backend_task::error::TaskError;
use crate::backend_task::{NETWORK_REQUEST_TIMEOUT, await_managed_network_request_with_timeout};
use crate::context::AppContext;
use crate::model::token::{IdentityTokenIdentifier, tracked_token_ids};
use crate::wallet_backend::TokenBalanceSyncError;
use dash_sdk::Sdk;
use dash_sdk::dpp::identity::accessors::IdentityGettersV0;
use dash_sdk::platform::Identifier;
use std::collections::BTreeSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tokio_util::sync::CancellationToken;

use crate::backend_task::TaskResult;

const TOKEN_BALANCE_REFRESH_MAX_LIFETIME: Duration = NETWORK_REQUEST_TIMEOUT.saturating_mul(2);

/// How long a refresh waits for another one to finish before running its own.
const TOKEN_BALANCE_REFRESH_JOIN_LIMIT: Duration = NETWORK_REQUEST_TIMEOUT;

/// How often a waiting refresh checks whether the running one has finished.
const TOKEN_BALANCE_REFRESH_JOIN_POLL: Duration = Duration::from_millis(100);

/// The rows a balance request is checking while it owns the shared refresh slot.
#[derive(Debug)]
pub(crate) enum TokenBalanceRefreshScope {
    All,
    Pairs(BTreeSet<IdentityTokenIdentifier>),
}

struct TokenBalanceRefreshLease {
    context: Arc<AppContext>,
    released: AtomicBool,
    released_signal: CancellationToken,
}

impl TokenBalanceRefreshLease {
    fn release(&self) -> bool {
        if self.released.swap(true, Ordering::AcqRel) {
            return false;
        }
        self.context.active_token_balance_refresh.store(None);
        self.released_signal.cancel();
        true
    }
}

struct TokenBalanceRefreshGuard {
    lease: Arc<TokenBalanceRefreshLease>,
}

impl Drop for TokenBalanceRefreshGuard {
    fn drop(&mut self) {
        self.lease.release();
    }
}

impl AppContext {
    /// Refresh the newly cached token in the background without delaying the receipt.
    pub(super) fn spawn_token_creation_balance_refresh(
        self: &Arc<Self>,
        sender: crate::utils::egui_mpsc::SenderAsync<TaskResult>,
    ) {
        let context = Arc::clone(self);
        let shutdown = self.subtasks.cancellation_token.clone();
        let refresh = async move {
            // A refresh already running may have taken its watch sets before the token was cached.
            let deadline = tokio::time::Instant::now() + TOKEN_BALANCE_REFRESH_MAX_LIFETIME;
            let result = async {
                context.ensure_token_balance_reads_allowed()?;
                let guard = context
                    .begin_token_balance_refresh_after(
                        TOKEN_BALANCE_REFRESH_MAX_LIFETIME,
                        TokenBalanceRefreshScope::All,
                    )
                    .await?;
                context.ensure_token_balance_reads_allowed()?;
                let watch_sets = context.all_token_watch_sets()?;
                context
                    .run_token_balance_refresh(guard, watch_sets, sender, Some(deadline))
                    .await
            }
            .await;
            if let Err(error) = result {
                tracing::debug!(?error, "Could not refresh balances after token creation");
            }
        };
        let _ = self
            .subtasks
            .spawn_sync("token_creation_balance_refresh", async move {
                tokio::select! {
                    biased;
                    () = shutdown.cancelled() => {}
                    () = refresh => {}
                }
            });
    }

    pub async fn query_my_token_balances(
        self: &std::sync::Arc<Self>,
        sender: crate::utils::egui_mpsc::SenderAsync<TaskResult>,
    ) -> Result<BackendTaskSuccessResult, TaskError> {
        self.ensure_token_balance_reads_allowed()?;
        let watch_sets = self.all_token_watch_sets()?;
        let refresh_guard = self
            .begin_token_balance_refresh(TokenBalanceRefreshScope::All)
            .await?;
        self.run_token_balance_refresh(refresh_guard, watch_sets, sender, None)
            .await
    }

    fn all_token_watch_sets(&self) -> Result<Vec<(Identifier, Vec<Identifier>)>, TaskError> {
        let identities = self.load_local_qualified_identities()?;
        if identities.is_empty() {
            return Err(TaskError::NoIdentitiesFound);
        }
        let identity_ids = identities.iter().map(|qi| qi.identity.id()).collect();
        self.token_watch_sets(identity_ids)
    }

    /// Track `pairs` again and refresh their identities' balances in one pass.
    /// Asking for a balance is intent to track it: every earlier "stop
    /// tracking" of these pairs is undone first, otherwise the watch set would
    /// omit the very tokens the caller asked about.
    pub async fn track_token_balances_again(
        self: &std::sync::Arc<Self>,
        _sdk: &Sdk,
        pairs: Vec<IdentityTokenIdentifier>,
        sender: crate::utils::egui_mpsc::SenderAsync<TaskResult>,
    ) -> Result<BackendTaskSuccessResult, TaskError> {
        let Some((first, remaining)) = pairs.split_first() else {
            return Ok(BackendTaskSuccessResult::FetchedTokenBalances {
                read_identities: vec![],
            });
        };
        // Refusing admission must leave every dismissal in place.
        self.ensure_token_balance_reads_allowed()?;
        let refresh_guard = self
            .begin_token_balance_refresh(TokenBalanceRefreshScope::Pairs(
                pairs.iter().copied().collect(),
            ))
            .await?;
        self.clear_untracked_token_balance(*first)?;

        let result = async {
            for pair in remaining {
                self.clear_untracked_token_balance(*pair)?;
            }
            // Upstream replaces each identity's whole watch list.
            let identity_ids = pairs
                .iter()
                .map(|pair| pair.identity_id)
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect();
            let watch_sets = self.token_watch_sets(identity_ids)?;
            self.run_token_balance_refresh(refresh_guard, watch_sets, sender.clone(), None)
                .await
        }
        .await;
        // A clear committed even if the remaining clears or the refresh failed.
        if !refresh_published_balances(&result) {
            self.notify_cache_changed(crate::backend_task::CacheDomain::Tokens, &sender)
                .await;
        }
        result
    }

    /// Refresh `watch_sets` upstream under the refresh guard and the network
    /// timeout, then tell the screens to re-read the balances.
    async fn run_token_balance_refresh(
        self: &std::sync::Arc<Self>,
        refresh_guard: TokenBalanceRefreshGuard,
        watch_sets: Vec<(Identifier, Vec<Identifier>)>,
        sender: crate::utils::egui_mpsc::SenderAsync<TaskResult>,
        wait_until: Option<tokio::time::Instant>,
    ) -> Result<BackendTaskSuccessResult, TaskError> {
        let context = Arc::clone(self);
        let refreshed = await_managed_network_request_with_timeout(
            self.subtasks.clone(),
            "token_balance_refresh_reaper",
            NETWORK_REQUEST_TIMEOUT,
            async move {
                let _refresh_guard = refresh_guard;
                context
                    .refresh_upstream_token_balances(watch_sets, wait_until)
                    .await
            },
            |source| TaskError::TokenBalanceRefreshTimeout { source },
        )
        .await?;
        // A partly read refresh published the identities it did read.
        if refresh_published_balances(&refreshed) {
            self.notify_cache_changed(crate::backend_task::CacheDomain::Tokens, &sender)
                .await;
        }
        refreshed.map(
            |read_identities| BackendTaskSuccessResult::FetchedTokenBalances { read_identities },
        )
    }

    /// Stop tracking one identity-token balance. Un-watches the pair in the
    /// upstream sync loop so its background pass stops fetching the balance and
    /// the pair leaves the published snapshot, records the dismissal so later
    /// refreshes do not re-watch it, then drops it from the saved My Tokens
    /// ordering and nudges the UI to re-read the snapshot. The token stays in
    /// DET's registry: re-importing it, or explicitly checking that identity's
    /// balance, tracks the pair again.
    pub async fn stop_tracking_token_balance(
        &self,
        pair: IdentityTokenIdentifier,
        sender: crate::utils::egui_mpsc::SenderAsync<TaskResult>,
    ) -> Result<BackendTaskSuccessResult, TaskError> {
        self.wallet_backend()?
            .unwatch_identity_token(pair.identity_id, pair.token_id)
            .await;
        self.mark_token_balance_untracked(pair)?;
        self.remove_token_balance(pair)?;
        self.notify_cache_changed(crate::backend_task::CacheDomain::Tokens, &sender)
            .await;
        Ok(BackendTaskSuccessResult::FetchedTokenBalances {
            read_identities: vec![],
        })
    }

    /// The tokens DET watches upstream for each identity: every token in the
    /// local registry, minus the pairs the user stopped tracking.
    ///
    /// Upstream's watch set is in-memory and replaced wholesale per identity,
    /// so each refresh must rebuild it from DET's persisted state.
    fn token_watch_sets(
        &self,
        identity_ids: Vec<Identifier>,
    ) -> Result<Vec<(Identifier, Vec<Identifier>)>, TaskError> {
        let token_ids: Vec<Identifier> = self.get_all_known_tokens()?.keys().copied().collect();
        let untracked = self.untracked_token_balances()?;

        Ok(identity_ids
            .into_iter()
            .map(|identity_id| {
                let watched =
                    tracked_token_ids(token_ids.iter().copied(), &untracked, identity_id).collect();
                (identity_id, watched)
            })
            .collect())
    }

    /// Refuse a balance read until this context's wallet backend has synced
    /// its masternode list and is not stopping. Every caller goes through
    /// these tasks, so the gate lives here rather than in each screen: a
    /// proof-verifying read sent earlier fails and gets the queried node banned.
    fn ensure_token_balance_reads_allowed(&self) -> Result<(), TaskError> {
        self.wallet_backend()?
            .admit_token_balance_read()
            .map_err(token_balance_sync_task_error)
    }

    /// Whether a token balance refresh is running anywhere in the app. The
    /// guard is app-wide, so a second surface asking now waits for it.
    pub fn token_balance_refresh_in_flight(&self) -> bool {
        self.active_token_balance_refresh.load().is_some()
    }

    /// Whether the active request is checking this row, including requests from other screens.
    pub(crate) fn token_balance_refresh_covers(&self, pair: &IdentityTokenIdentifier) -> bool {
        self.active_token_balance_refresh
            .load()
            .as_deref()
            .is_some_and(|scope| match scope {
                TokenBalanceRefreshScope::All => true,
                TokenBalanceRefreshScope::Pairs(pairs) => pairs.contains(pair),
            })
    }

    async fn begin_token_balance_refresh(
        self: &Arc<Self>,
        scope: TokenBalanceRefreshScope,
    ) -> Result<TokenBalanceRefreshGuard, TaskError> {
        self.begin_token_balance_refresh_after(TOKEN_BALANCE_REFRESH_JOIN_LIMIT, scope)
            .await
    }

    /// Take the app-wide refresh guard, waiting up to `join_limit` for a
    /// refresh already running: it may not have seen this caller's changes,
    /// so this one runs its own pass after it.
    async fn begin_token_balance_refresh_after(
        self: &Arc<Self>,
        join_limit: Duration,
        scope: TokenBalanceRefreshScope,
    ) -> Result<TokenBalanceRefreshGuard, TaskError> {
        let scope = Arc::new(scope);
        let deadline = tokio::time::Instant::now() + join_limit;
        loop {
            match self.begin_token_balance_refresh_with_timeout(
                TOKEN_BALANCE_REFRESH_MAX_LIFETIME,
                &scope,
            ) {
                Err(TaskError::TokenBalanceRefreshInProgress)
                    if tokio::time::Instant::now() < deadline =>
                {
                    tokio::time::sleep(TOKEN_BALANCE_REFRESH_JOIN_POLL).await;
                }
                outcome => return outcome,
            }
        }
    }

    fn begin_token_balance_refresh_with_timeout(
        self: &Arc<Self>,
        max_lifetime: Duration,
        scope: &Arc<TokenBalanceRefreshScope>,
    ) -> Result<TokenBalanceRefreshGuard, TaskError> {
        let previous = self.active_token_balance_refresh.compare_and_swap(
            &None::<Arc<TokenBalanceRefreshScope>>,
            Some(Arc::clone(scope)),
        );
        if previous.is_some() {
            return Err(TaskError::TokenBalanceRefreshInProgress);
        }

        let lease = Arc::new(TokenBalanceRefreshLease {
            context: Arc::clone(self),
            released: AtomicBool::new(false),
            released_signal: CancellationToken::new(),
        });
        let timeout_lease = Arc::clone(&lease);
        let released_signal = lease.released_signal.clone();
        let deadline = tokio::time::Instant::now() + max_lifetime;
        tokio::spawn(async move {
            tokio::select! {
                _ = tokio::time::sleep_until(deadline) => {
                    if timeout_lease.release() {
                        tracing::debug!(
                            timeout_ms = max_lifetime.as_millis() as u64,
                            "Released a token balance refresh guard after its maximum lifetime"
                        );
                    }
                }
                _ = released_signal.cancelled() => {}
            }
        });

        Ok(TokenBalanceRefreshGuard { lease })
    }

    /// Register each identity's watch set with upstream, run a sync pass that
    /// sees it, and republish DET's balance snapshot.
    async fn refresh_upstream_token_balances(
        &self,
        watch_sets: Vec<(Identifier, Vec<Identifier>)>,
        wait_until: Option<tokio::time::Instant>,
    ) -> Result<Vec<Identifier>, TaskError> {
        let backend = self.wallet_backend()?;
        let sync = backend.sync_token_balances_now(watch_sets, wait_until);
        let result = if let Some(deadline) = wait_until {
            tokio::time::timeout_at(deadline, sync)
                .await
                .map_err(|source| TaskError::TokenBalanceRefreshTimeout { source })?
        } else {
            sync.await
        };
        result.map_err(token_balance_sync_task_error)
    }
}

fn refresh_published_balances<T>(result: &Result<T, TaskError>) -> bool {
    matches!(
        result,
        Ok(_) | Err(TaskError::TokenBalancesNotChecked { .. })
    )
}

fn token_balance_sync_task_error(error: TokenBalanceSyncError) -> TaskError {
    match error {
        TokenBalanceSyncError::SyncStopped => TaskError::TokenBalanceRefreshDisconnected,
        TokenBalanceSyncError::MasternodesNotReady => TaskError::MasternodeListSyncPending,
        TokenBalanceSyncError::UpstreamPassStillRunning => {
            TaskError::TokenBalanceRefreshTookTooLong
        }
        TokenBalanceSyncError::NotRead { unread, read } => TaskError::TokenBalancesNotChecked {
            identities: unread,
            read_identities: read,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app_dir::ensure_env_file;
    use crate::context::connection_status::ConnectionStatus;
    use crate::database::test_helpers::create_database_at_path;
    use crate::utils::egui_mpsc::SenderAsync;
    use crate::utils::tasks::TaskManager;
    use dash_sdk::dpp::dashcore::Network;
    use dash_sdk::dpp::data_contract::associated_token::token_configuration::TokenConfiguration;
    use dash_sdk::dpp::data_contract::associated_token::token_configuration::v0::TokenConfigurationV0;
    use std::sync::Arc;
    use tokio::sync::mpsc::Receiver;

    /// Offline, wired context — real k/v store and wallet backend, no network.
    /// The receiver is held so the cache notification can be delivered.
    struct Fixture {
        ctx: Arc<AppContext>,
        sender: SenderAsync<TaskResult>,
        rx: Receiver<TaskResult>,
        _dir: tempfile::TempDir,
    }

    async fn fixture() -> Fixture {
        fixture_with_sdk(None).await
    }

    async fn fixture_with_sdk(sdk: Option<Sdk>) -> Fixture {
        let dir = tempfile::tempdir().expect("tempdir");
        let data_dir = dir.path().to_path_buf();
        ensure_env_file(&data_dir).expect("write .env");
        let db = Arc::new(create_database_at_path(&data_dir.join("data.db")).expect("db"));
        let app_kv = AppContext::open_app_kv(&data_dir).expect("app kv");
        let secret_store = AppContext::open_secret_store(&data_dir).expect("secret store");
        let ctx = AppContext::new(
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
        .expect("offline testnet AppContext");

        if let Some(sdk) = sdk {
            ctx.sdk.store(Arc::new(sdk));
        }
        let (tx, rx) = tokio::sync::mpsc::channel::<TaskResult>(32);
        let sender = SenderAsync::new(tx, ctx.egui_ctx().clone());
        ctx.ensure_wallet_backend(sender.clone())
            .await
            .expect("wire wallet backend offline");

        Fixture {
            ctx,
            sender,
            rx,
            _dir: dir,
        }
    }

    fn ident(byte: u8) -> Identifier {
        Identifier::from([byte; 32])
    }

    /// Put a token in DET's local registry, as importing one would.
    fn register_token(ctx: &AppContext, token_id: Identifier, alias: &str) {
        ctx.insert_token(
            &token_id,
            alias,
            TokenConfiguration::V0(TokenConfigurationV0::default_most_restrictive()),
            &ident(200),
            0,
        )
        .expect("insert token");
    }

    /// The tokens a balance refresh would re-register upstream for `identity`.
    fn watched(ctx: &AppContext, identity: Identifier) -> Vec<Identifier> {
        ctx.token_watch_sets(vec![identity])
            .expect("watch sets")
            .pop()
            .expect("one watch set per identity")
            .1
    }

    /// The registry is sorted by alias, so watch sets come back in that order.
    fn tokens(ctx: &AppContext) -> (Identifier, Identifier) {
        let (alpha, beta) = (ident(1), ident(2));
        register_token(ctx, alpha, "Alpha");
        register_token(ctx, beta, "Beta");
        (alpha, beta)
    }

    fn pair(identity_id: Identifier, token_id: Identifier) -> IdentityTokenIdentifier {
        IdentityTokenIdentifier {
            identity_id,
            token_id,
        }
    }

    async fn wait_for_creator(f: &Fixture) {
        tokio::time::timeout(Duration::from_secs(5), async {
            while f.ctx.subtasks.is_active("token_creation_balance_refresh") {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("creator refresh finishes");
    }

    fn counted_identity(
        f: &Fixture,
        identity: Identifier,
    ) -> Arc<crate::wallet_backend::kv_test_support::FailingKv> {
        let store = Arc::new(crate::wallet_backend::kv_test_support::FailingKv::default());
        f.ctx
            .set_det_kv_override_for_test(crate::wallet_backend::DetKv::from_store(store.clone()));
        let owner = crate::context::test_support::bare_user_identity(identity, f.ctx.network);
        f.ctx
            .insert_local_qualified_identity(&owner, &None)
            .unwrap();
        store
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn creation_balance_refresh_stops_after_disconnect_and_shutdown() {
        for shutdown in [false, true] {
            let f = fixture().await;
            let backend = f.ctx.wallet_backend().unwrap();
            backend.mark_quorum_keys_ready_for_test();
            if shutdown {
                backend.shutdown().await;
            } else {
                backend.stop_in_place().await;
            }
            let store = counted_identity(&f, ident(10));
            let reads_before = store.read_count();
            f.ctx.spawn_token_creation_balance_refresh(f.sender.clone());
            tokio::time::timeout(Duration::from_secs(1), wait_for_creator(&f))
                .await
                .expect("closed backend must not retry");
            assert_eq!(store.read_count(), reads_before);
        }
    }

    #[tokio::test]
    async fn creation_balance_refresh_installs_watch_lists_once_while_upstream_is_busy() {
        use dash_sdk::dpp::balances::credits::TokenAmount;
        use dash_sdk::platform::tokens::identity_token_balances::{
            IdentityTokenBalances, IdentityTokenBalancesQuery,
        };
        let identity = ident(10);
        let old = ident(1);
        let new = ident(2);
        let mut sdk = dash_sdk::SdkBuilder::new_mock()
            .with_version(dash_sdk::dpp::version::PlatformVersion::latest())
            .build()
            .unwrap();
        for token_ids in [vec![old], vec![old, new]] {
            sdk.mock()
                .expect_fetch_many::<Identifier, TokenAmount, _, IdentityTokenBalances>(
                    IdentityTokenBalancesQuery {
                        identity_id: identity,
                        token_ids: token_ids.clone(),
                    },
                    Some(token_ids.into_iter().map(|id| (id, Some(1000))).collect()),
                )
                .await
                .unwrap();
        }
        let f = fixture_with_sdk(Some(sdk.clone())).await;
        let store = counted_identity(&f, identity);
        register_token(&f.ctx, old, "Alpha");
        let backend = f.ctx.wallet_backend().unwrap();
        backend.mark_quorum_keys_ready_for_test();
        let held_response = sdk.mock();
        let running = backend.clone();
        let first = tokio::spawn(async move {
            running
                .sync_token_balances_now(vec![(identity, vec![old])], None)
                .await
        });
        tokio::time::timeout(Duration::from_secs(5), async {
            while !backend.token_sync_state_for_test(identity).await.0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("upstream owns its slot");
        register_token(&f.ctx, new, "Beta");
        f.ctx.spawn_token_creation_balance_refresh(f.sender.clone());
        tokio::time::timeout(Duration::from_secs(5), async {
            while !backend
                .token_sync_state_for_test(identity)
                .await
                .1
                .contains(&new)
            {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("creator installs its new watch list");
        let reads_after_install = store.read_count();
        tokio::time::sleep(Duration::from_secs(12)).await;
        let reads_while_busy = store.read_count();
        drop(held_response);
        first.await.unwrap().unwrap();
        wait_for_creator(&f).await;
        assert_eq!(
            reads_while_busy, reads_after_install,
            "waiting must not reload the identity roster"
        );
        assert_eq!(
            f.ctx.identity_token_balances().unwrap()[&pair(identity, new)].balance,
            1000,
            "a fresh pass must read the new token after the old pass ends"
        );
    }

    #[tokio::test]
    async fn creation_balance_refresh_retries_local_admission_without_reloading() {
        let f = fixture().await;
        let store = counted_identity(&f, ident(10));
        f.ctx
            .wallet_backend()
            .unwrap()
            .mark_quorum_keys_ready_for_test();
        let guard = f
            .ctx
            .begin_token_balance_refresh(TokenBalanceRefreshScope::All)
            .await
            .unwrap();
        let before = store.read_count();
        f.ctx.spawn_token_creation_balance_refresh(f.sender.clone());
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(store.read_count(), before);
        assert!(f.ctx.subtasks.is_active("token_creation_balance_refresh"));
        drop(guard);
        wait_for_creator(&f).await;
        assert!(
            store.read_count() > before,
            "the retry must eventually load the roster"
        );
    }

    #[tokio::test]
    async fn creation_balance_refresh_cancels_while_waiting_for_local_admission() {
        let f = fixture().await;
        let store = counted_identity(&f, ident(10));
        f.ctx
            .wallet_backend()
            .unwrap()
            .mark_quorum_keys_ready_for_test();
        let _guard = f
            .ctx
            .begin_token_balance_refresh(TokenBalanceRefreshScope::All)
            .await
            .unwrap();
        let before = store.read_count();
        f.ctx.spawn_token_creation_balance_refresh(f.sender.clone());
        tokio::task::yield_now().await;
        f.ctx.subtasks.cancellation_token.cancel();
        wait_for_creator(&f).await;
        assert_eq!(store.read_count(), before);
    }

    #[tokio::test]
    async fn tokens_review_the_active_balance_request_reports_only_its_own_pairs() {
        let f = fixture().await;
        let target = pair(ident(1), ident(2));
        let other = pair(ident(1), ident(3));
        let guard = f
            .ctx
            .begin_token_balance_refresh(TokenBalanceRefreshScope::Pairs([target].into()))
            .await
            .unwrap();
        assert!(f.ctx.token_balance_refresh_in_flight());
        assert!(f.ctx.token_balance_refresh_covers(&target));
        assert!(!f.ctx.token_balance_refresh_covers(&other));
        drop(guard);
        assert!(!f.ctx.token_balance_refresh_covers(&target));
        let _full = f
            .ctx
            .begin_token_balance_refresh(TokenBalanceRefreshScope::All)
            .await
            .unwrap();
        assert!(f.ctx.token_balance_refresh_covers(&target));
        assert!(f.ctx.token_balance_refresh_covers(&other));
    }

    /// A refresh that meets another one waits for it and then runs, so a
    /// refresh after a token operation never fails on a collision.
    #[tokio::test]
    async fn a_second_refresh_waits_for_the_one_in_flight() {
        let f = fixture().await;
        let first_refresh = f
            .ctx
            .begin_token_balance_refresh(TokenBalanceRefreshScope::All)
            .await
            .expect("first refresh must acquire the single-flight guard");

        let ctx = Arc::clone(&f.ctx);
        let second = tokio::spawn(async move {
            ctx.begin_token_balance_refresh(TokenBalanceRefreshScope::All)
                .await
                .is_ok()
        });
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        assert!(!second.is_finished(), "the second refresh waits");
        drop(first_refresh);
        let joined = tokio::time::timeout(std::time::Duration::from_secs(5), second)
            .await
            .expect("the second refresh starts once the first ends")
            .expect("join");
        assert!(joined);
    }

    /// The wait for another refresh is bounded.
    #[tokio::test]
    async fn a_refresh_stops_waiting_for_one_that_does_not_end() {
        let f = fixture().await;
        let _first_refresh = f
            .ctx
            .begin_token_balance_refresh(TokenBalanceRefreshScope::All)
            .await
            .expect("first refresh must acquire the single-flight guard");
        assert!(matches!(
            f.ctx
                .begin_token_balance_refresh_after(
                    std::time::Duration::from_millis(200),
                    TokenBalanceRefreshScope::All
                )
                .await,
            Err(TaskError::TokenBalanceRefreshInProgress)
        ));
    }

    #[tokio::test]
    async fn unbounded_refresh_hang_eventually_releases_single_flight_guard() {
        let f = fixture().await;
        let refresh_guard = f
            .ctx
            .begin_token_balance_refresh_with_timeout(
                std::time::Duration::from_millis(10),
                &Arc::new(TokenBalanceRefreshScope::All),
            )
            .expect("hung refresh must acquire the single-flight guard");

        let result = await_managed_network_request_with_timeout(
            f.ctx.subtasks.clone(),
            "pending_token_balance_refresh_test",
            std::time::Duration::from_millis(1),
            async move {
                let _refresh_guard = refresh_guard;
                std::future::pending::<Result<(), TaskError>>().await
            },
            |source| TaskError::TokenBalanceRefreshTimeout { source },
        )
        .await;
        assert!(matches!(
            result,
            Err(TaskError::TokenBalanceRefreshTimeout { .. })
        ));

        let reacquired_guard = tokio::time::timeout(std::time::Duration::from_secs(1), async {
            loop {
                match f.ctx.begin_token_balance_refresh_with_timeout(
                    TOKEN_BALANCE_REFRESH_MAX_LIFETIME,
                    &Arc::new(TokenBalanceRefreshScope::All),
                ) {
                    Ok(guard) => break guard,
                    Err(TaskError::TokenBalanceRefreshInProgress) => {
                        tokio::time::sleep(std::time::Duration::from_millis(1)).await;
                    }
                    Err(error) => panic!("unexpected refresh error: {error:?}"),
                }
            }
        })
        .await
        .expect("the hung refresh must release its single-flight guard");
        drop(reacquired_guard);
    }

    /// Every balance read waits for the masternode list, whichever screen
    /// asks: a refusal happens before the refresh guard is taken and before
    /// any dismissal is undone.
    #[tokio::test]
    async fn balance_reads_are_refused_until_the_masternode_list_is_synced() {
        let f = fixture().await;
        f.ctx
            .wallet_backend()
            .expect("wired backend")
            .mark_started_for_test();
        let (alpha, beta) = tokens(&f.ctx);
        let identity = ident(10);
        f.ctx
            .stop_tracking_token_balance(pair(identity, alpha), f.sender.clone())
            .await
            .expect("stop tracking");
        assert!(!f.ctx.connection_status().masternodes_ready());
        let sdk = f.ctx.sdk();

        assert!(matches!(
            f.ctx.query_my_token_balances(f.sender.clone()).await,
            Err(TaskError::MasternodeListSyncPending)
        ));
        assert!(matches!(
            f.ctx
                .track_token_balances_again(&sdk, vec![pair(identity, alpha)], f.sender.clone())
                .await,
            Err(TaskError::MasternodeListSyncPending)
        ));

        assert_eq!(
            watched(&f.ctx, identity),
            vec![beta],
            "a refused read leaves the dismissal in place"
        );
        assert!(!f.ctx.token_balance_refresh_in_flight());
    }

    /// Reads are admitted by the target backend's own session: a ready shared
    /// status does not admit a backend whose masternode list is not synced,
    /// and a disconnect re-arms that backend's gate.
    #[tokio::test]
    async fn balance_reads_wait_for_the_target_backend_session() {
        let f = fixture().await;
        let (alpha, _) = tokens(&f.ctx);
        let identity = ident(10);
        let sdk = f.ctx.sdk();
        let refused = |result: Result<BackendTaskSuccessResult, TaskError>| {
            matches!(result, Err(TaskError::MasternodeListSyncPending))
        };
        let backend = f.ctx.wallet_backend().expect("wired backend");
        backend.mark_started_for_test();
        f.ctx.connection_status().set_masternodes_ready(true);
        assert!(refused(
            f.ctx.query_my_token_balances(f.sender.clone()).await
        ));
        assert!(refused(
            f.ctx
                .track_token_balances_again(&sdk, vec![pair(identity, alpha)], f.sender.clone())
                .await
        ));

        backend.mark_quorum_keys_ready_for_test();
        assert!(matches!(
            f.ctx.query_my_token_balances(f.sender.clone()).await,
            Err(TaskError::NoIdentitiesFound)
        ));

        backend.stop_in_place().await;
        assert!(matches!(
            f.ctx.query_my_token_balances(f.sender.clone()).await,
            Err(TaskError::TokenBalanceRefreshDisconnected)
        ));
    }

    /// Waiting does not help a read refused while disconnected or before the
    /// wallet backend is wired, so neither says the network is syncing.
    #[tokio::test]
    async fn a_refused_read_names_why_when_waiting_would_not_help() {
        let f = fixture().await;
        assert!(matches!(
            f.ctx.query_my_token_balances(f.sender.clone()).await,
            Err(TaskError::TokenBalanceRefreshDisconnected)
        ));

        let dir = tempfile::tempdir().expect("tempdir");
        let unwired = crate::context::test_support::test_app_context(dir.path());
        assert!(matches!(
            unwired.query_my_token_balances(f.sender.clone()).await,
            Err(TaskError::WalletBackendNotYetWired)
        ));
    }

    #[tokio::test]
    async fn retracking_notifies_after_a_partially_cleared_batch() {
        use dash_sdk::dpp::platform_value::string_encoding::Encoding;
        let mut f = fixture().await;
        let identity = ident(10);
        let store = counted_identity(&f, identity);
        f.ctx
            .wallet_backend()
            .unwrap()
            .mark_quorum_keys_ready_for_test();
        let (first, second) = (pair(identity, ident(1)), pair(identity, ident(2)));
        f.ctx.mark_token_balance_untracked(first).unwrap();
        f.ctx.mark_token_balance_untracked(second).unwrap();
        store.fail_next_deletes_containing(&second.token_id.to_string(Encoding::Base58), 1);

        let outcome = f
            .ctx
            .track_token_balances_again(&f.ctx.sdk(), vec![first, second], f.sender.clone())
            .await;
        assert!(
            matches!(outcome, Err(TaskError::TokenStorage { .. })),
            "{outcome:?}"
        );
        assert_eq!(f.ctx.untracked_token_balances().unwrap(), [second].into());
        assert_eq!(token_cache_updates(&mut f.rx), 1);
    }

    #[tokio::test]
    async fn retracking_notifies_after_a_watch_set_read_fails() {
        let mut f = fixture().await;
        let identity = ident(10);
        let store = counted_identity(&f, identity);
        f.ctx
            .wallet_backend()
            .unwrap()
            .mark_quorum_keys_ready_for_test();
        let (token, _) = tokens(&f.ctx);
        let dismissed = pair(identity, token);
        f.ctx.mark_token_balance_untracked(dismissed).unwrap();
        store.fail_all_reads(true);

        let outcome = f
            .ctx
            .track_token_balances_again(&f.ctx.sdk(), vec![dismissed], f.sender.clone())
            .await;
        assert!(
            matches!(outcome, Err(TaskError::TokenStorage { .. })),
            "{outcome:?}"
        );
        assert!(f.ctx.untracked_token_balances().unwrap().is_empty());
        assert_eq!(token_cache_updates(&mut f.rx), 1);
    }

    #[tokio::test]
    async fn retracking_notifies_when_the_balance_refresh_cannot_start() {
        let mut f = fixture().await;
        f.ctx
            .wallet_backend()
            .unwrap()
            .mark_quorum_keys_ready_for_test();
        let hidden = pair(ident(10), ident(1));
        f.ctx.mark_token_balance_untracked(hidden).unwrap();
        f.ctx.subtasks.shutdown_async().await.unwrap();

        let outcome = f
            .ctx
            .track_token_balances_again(&f.ctx.sdk(), vec![hidden], f.sender.clone())
            .await;
        assert!(
            matches!(outcome, Err(TaskError::TaskManagerShuttingDown)),
            "{outcome:?}"
        );
        assert!(f.ctx.untracked_token_balances().unwrap().is_empty());
        assert_eq!(token_cache_updates(&mut f.rx), 1);
    }

    fn token_cache_updates(rx: &mut Receiver<TaskResult>) -> usize {
        std::iter::from_fn(|| rx.try_recv().ok())
            .filter(|result| {
                matches!(
                    result, TaskResult::CacheUpdated(update)
                        if update.domain == crate::backend_task::CacheDomain::Tokens
                )
            })
            .count()
    }

    /// A refresh that read some identities but not all still tells the
    /// screens to re-read the balances it published.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_partly_read_refresh_still_notifies_the_token_cache() {
        let directory = tempfile::tempdir().expect("app data directory");
        let ctx = crate::context::test_support::test_app_context_for_network(
            directory.path(),
            Network::Regtest,
        );
        use dash_sdk::dpp::balances::credits::TokenAmount;
        use dash_sdk::platform::tokens::identity_token_balances::{
            IdentityTokenBalances, IdentityTokenBalancesQuery,
        };
        let read = ident(1);
        let unread = ident(3);
        let token = ident(2);
        // Only the first identity has a successful response.
        let mut sdk = dash_sdk::SdkBuilder::new_mock()
            .with_network(Network::Regtest)
            .build()
            .expect("mock Platform SDK");
        sdk.mock()
            .expect_fetch_many::<Identifier, TokenAmount, _, IdentityTokenBalances>(
                IdentityTokenBalancesQuery {
                    identity_id: read,
                    token_ids: vec![token],
                },
                Some([(token, Some(10))].into_iter().collect()),
            )
            .await
            .expect("mock the successful identity read");
        ctx.sdk.store(Arc::new(sdk));
        let (tx, mut rx) = tokio::sync::mpsc::channel::<TaskResult>(64);
        let sender = SenderAsync::new(tx, ctx.egui_ctx().clone());
        ctx.ensure_wallet_backend(sender.clone())
            .await
            .expect("wallet backend");
        let backend = ctx.wallet_backend().expect("wired wallet backend");
        backend.mark_started_for_test();
        backend.mark_quorum_keys_ready_for_test();
        register_token(&ctx, token, "Coffee");

        let outcome = ctx
            .track_token_balances_again(
                &ctx.sdk(),
                vec![pair(read, token), pair(unread, token)],
                sender,
            )
            .await;
        backend.shutdown().await;
        assert!(
            matches!(&outcome, Err(TaskError::TokenBalancesNotChecked { identities, read_identities })
                if identities == &[unread] && read_identities == &[read]),
            "{outcome:?}"
        );
        assert_eq!(token_cache_updates(&mut rx), 1);
    }

    /// Upstream's own pass outlasting the wait is reported as slow, not as a
    /// refresh to retry quietly.
    #[test]
    fn a_long_upstream_pass_is_reported_as_slow() {
        assert!(matches!(
            token_balance_sync_task_error(TokenBalanceSyncError::UpstreamPassStillRunning),
            TaskError::TokenBalanceRefreshTookTooLong
        ));
    }

    /// Dismissing a balance must survive "Refresh My Tokens": the pair stays
    /// out of the identity's watch set, and only that identity is affected.
    #[tokio::test]
    async fn stopped_pair_is_not_rewatched_by_a_refresh() {
        let f = fixture().await;
        let (alpha, beta) = tokens(&f.ctx);
        let (identity, other_identity) = (ident(10), ident(11));

        f.ctx
            .stop_tracking_token_balance(pair(identity, alpha), f.sender.clone())
            .await
            .expect("stop tracking");

        assert_eq!(watched(&f.ctx, identity), vec![beta]);
        assert_eq!(watched(&f.ctx, other_identity), vec![alpha, beta]);
    }

    /// Explicitly checking a dismissed balance tracks that one pair again.
    #[tokio::test]
    async fn retracking_a_pair_restores_it_to_the_watch_set() {
        let f = fixture().await;
        let (alpha, beta) = tokens(&f.ctx);
        let identity = ident(10);

        f.ctx
            .stop_tracking_token_balance(pair(identity, alpha), f.sender.clone())
            .await
            .expect("stop tracking");
        f.ctx
            .clear_untracked_token_balance(pair(identity, alpha))
            .expect("re-track pair");

        assert_eq!(watched(&f.ctx, identity), vec![alpha, beta]);
    }

    /// Re-importing a token tracks it again for every identity that dismissed
    /// it — the "you can re-add it later" promise the remove dialog makes.
    #[tokio::test]
    async fn reimporting_a_token_retracks_it_for_every_identity() {
        let f = fixture().await;
        let (alpha, beta) = tokens(&f.ctx);
        let (first, second) = (ident(10), ident(11));

        for identity in [first, second] {
            f.ctx
                .stop_tracking_token_balance(pair(identity, alpha), f.sender.clone())
                .await
                .expect("stop tracking");
        }
        f.ctx
            .clear_untracked_token(&alpha)
            .expect("re-import token");

        assert_eq!(watched(&f.ctx, first), vec![alpha, beta]);
        assert_eq!(watched(&f.ctx, second), vec![alpha, beta]);
    }
}
