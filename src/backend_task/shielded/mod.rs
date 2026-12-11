use crate::backend_task::BackendTaskSuccessResult;
use crate::backend_task::error::TaskError;
use crate::context::AppContext;
use crate::context::feature_gate::{Check, FeatureGate};
use crate::model::amount::validate_nonzero_amount;
use crate::model::fee_estimation::ShieldFromCoreFunding;
use crate::model::wallet::WalletSeedHash;
use crate::wallet_backend::PlatformPathIndex;
use dash_sdk::Error as SdkError;
use dash_sdk::dpp::address_funds::{OrchardAddress, PlatformAddress};
use dash_sdk::dpp::dashcore::Address;
use std::sync::Arc;

// TODO(shielded-identity-transfers): moving credits between identities and the
// shielded pool (protocol version 14), and shielding to another wallet, are not
// offered yet. See https://github.com/dashpay/dash-evo-tool/issues/1105
/// The shielded-pool operations DET dispatches into the upstream
/// `platform-wallet` coordinator.
///
/// Sync, nullifier scanning, key derivation and the commitment tree are all
/// owned by the upstream coordinator, so only the five fund-moving operations
/// remain here. Balance/notes/activity are read through the push snapshot and
/// the coordinator store, not through a task.
#[derive(Debug, Clone, PartialEq)]
pub enum ShieldedTask {
    /// Finish the interrupted Type 18 transfer selected by the user.
    ResumeAssetLock {
        seed_hash: WalletSeedHash,
        out_point: dash_sdk::dpp::dashcore::OutPoint,
    },
    /// Shield core DASH directly into the shielded pool via asset lock (Type 18).
    ShieldFromAssetLock {
        seed_hash: WalletSeedHash,
        amount_duffs: u64,
    },

    /// Shield credits from the wallet's platform balance into the shielded
    /// pool (Type 15). Upstream selects the input addresses; DET does not pick
    /// a `from_address` or manage nonces.
    ShieldFromBalance {
        seed_hash: WalletSeedHash,
        amount: u64,
    },

    /// Private transfer within the shielded pool (Type 16).
    ShieldedTransfer {
        seed_hash: WalletSeedHash,
        amount: u64,
        /// Serialized Orchard payment address (43 raw bytes).
        recipient_address_bytes: Vec<u8>,
    },

    /// Unshield credits to a platform address (Type 17).
    UnshieldCredits {
        seed_hash: WalletSeedHash,
        amount: u64,
        to_platform_address: PlatformAddress,
    },

    /// Withdraw from the shielded pool directly to a core L1 address (Type 19).
    ShieldedWithdrawal {
        seed_hash: WalletSeedHash,
        amount: u64,
        to_core_address: Address,
    },
}

/// How long a shield from Platform waits for the address sync pass it starts
/// before reporting success; a slower pass finishes in the background.
const POST_SHIELD_ADDRESS_SYNC_WAIT: std::time::Duration = std::time::Duration::from_secs(10);

pub(super) fn shielded_operations_unavailable_error(ctx: &AppContext) -> Option<TaskError> {
    match FeatureGate::ShieldedOperations.first_unmet_check(ctx) {
        None => None,
        Some(
            Check::MinRole(_) | Check::Experimental(_) | Check::IndexOnlyDocumentDeleteSupported,
        ) => Some(TaskError::ShieldedOperationsRoleUnavailable),
    }
}

impl AppContext {
    /// Run a shielded-pool task by forwarding to the upstream coordinator
    /// through the [`WalletBackend`](crate::wallet_backend::WalletBackend)
    /// shielded ops. Each op already maps upstream errors via
    /// `map_shielded_op_error`, so this layer is a thin adapter: it shapes the
    /// task payload into the backend call and refreshes the frame-safe balance
    /// snapshot once the op confirms.
    ///
    /// Binding is handled at unlock time (`bootstrap_wallet_addresses_jit` →
    /// `ensure_shielded_bound`); an operation on a still-unbound wallet surfaces
    /// [`TaskError::ShieldedNotBound`].
    pub async fn run_shielded_task(
        self: &Arc<Self>,
        task: ShieldedTask,
    ) -> Result<BackendTaskSuccessResult, TaskError> {
        if let Some(error) = shielded_operations_unavailable_error(self) {
            tracing::warn!(
                ?error,
                "Refused a shielded fund movement because shielded operations are unavailable"
            );
            return Err(error);
        }

        let backend = self.wallet_backend()?;
        let result = self.run_shielded_task_inner(task, backend.as_ref()).await;
        super::contextualize_wallet_backend_dapi_result(result, backend.as_ref())
    }

    async fn run_shielded_task_inner(
        self: &Arc<Self>,
        task: ShieldedTask,
        backend: &crate::wallet_backend::WalletBackend,
    ) -> Result<BackendTaskSuccessResult, TaskError> {
        match task {
            ShieldedTask::ResumeAssetLock {
                seed_hash,
                out_point,
            } => {
                backend.resume_pending_shield(seed_hash, out_point).await?;
                self.refresh_shielded_balance_snapshot(&seed_hash).await;
                Ok(BackendTaskSuccessResult::ShieldedFromAssetLock {
                    seed_hash,
                    amount: None,
                })
            }
            ShieldedTask::ShieldFromAssetLock {
                seed_hash,
                amount_duffs,
            } => {
                use platform_wallet::wallet::asset_lock::AssetLockFunding;

                // The asset lock must also cover the shielded fee; upstream
                // passes the whole lock value (minus that flat fee) to the
                // recipient, so we size the lock to `amount + fee`. A fee that
                // cannot be read stops the shield before any funds move.
                let result = self
                    .shield_from_core_with(seed_hash, amount_duffs, async |shield| {
                        // Deposit into this wallet's own default Orchard address. The
                        // keys are bound at unlock; an unbound wallet has no address.
                        let raw = backend
                            .shielded_default_address(&seed_hash, 0)
                            .await?
                            .ok_or(TaskError::ShieldedNotBound)?;
                        let recipient = OrchardAddress::from_raw_bytes(&raw)
                            .map_err(|_| TaskError::ShieldedInvalidRecipientAddress)?;

                        let funding = AssetLockFunding::FromWalletBalance {
                            amount_duffs: shield.lock_duffs,
                            account_index: 0,
                            max_fee_duffs: None,
                        };

                        backend
                            .shield_from_asset_lock(&seed_hash, funding, recipient, 0, None)
                            .await
                    })
                    .await?;

                self.refresh_shielded_balance_snapshot(&seed_hash).await;

                Ok(result)
            }

            ShieldedTask::ShieldFromBalance { seed_hash, amount } => {
                // The upstream op selects the funding platform addresses; DET
                // only supplies the wallet's address→path index for signing.
                let path_index = self.platform_path_index(&seed_hash)?;
                self.shield_from_platform_then_sync(
                    backend,
                    &seed_hash,
                    backend.shield_from_balance(
                        &seed_hash,
                        &path_index,
                        0,
                        crate::wallet_backend::SHIELD_FROM_BALANCE_PAYMENT_ACCOUNT,
                        amount,
                    ),
                    // The spent credits stay in both the planner's and DET's
                    // Platform balances until a pass reads them back.
                    backend.sync_platform_addresses_after_spend(POST_SHIELD_ADDRESS_SYNC_WAIT),
                )
                .await?;

                Ok(BackendTaskSuccessResult::ShieldedCreditsShielded { seed_hash, amount })
            }

            ShieldedTask::ShieldedTransfer {
                seed_hash,
                amount,
                recipient_address_bytes,
            } => {
                let recipient_raw: [u8; 43] = recipient_address_bytes
                    .as_slice()
                    .try_into()
                    .map_err(|_| TaskError::ShieldedInvalidRecipientAddress)?;

                backend
                    .shielded_transfer(&seed_hash, 0, &recipient_raw, amount, [0u8; 36])
                    .await?;

                self.refresh_shielded_balance_snapshot(&seed_hash).await;

                Ok(BackendTaskSuccessResult::ShieldedTransferComplete { seed_hash, amount })
            }

            ShieldedTask::UnshieldCredits {
                seed_hash,
                amount,
                to_platform_address,
            } => {
                let to_bech32m = to_platform_address.to_bech32m_string(self.network);
                backend
                    .shielded_unshield(&seed_hash, 0, &to_bech32m, amount)
                    .await?;

                self.refresh_shielded_balance_snapshot(&seed_hash).await;

                Ok(BackendTaskSuccessResult::ShieldedCreditsUnshielded { seed_hash, amount })
            }

            ShieldedTask::ShieldedWithdrawal {
                seed_hash,
                amount,
                to_core_address,
            } => {
                crate::model::validation::validate_shielded_withdrawal_amount(
                    amount,
                    backend.sdk().version(),
                )
                .map_err(|source| TaskError::ShieldedWithdrawalBelowMinimum { source })?;
                let to_core = to_core_address.to_string();
                // `core_fee_per_byte = 1`: the historical DET default for
                // shielded withdrawals; upstream prices the withdrawal document.
                backend
                    .shielded_withdraw(&seed_hash, 0, &to_core, amount, 1)
                    .await?;

                self.refresh_shielded_balance_snapshot(&seed_hash).await;

                Ok(BackendTaskSuccessResult::ShieldedWithdrawalComplete { seed_hash, amount })
            }
        }
    }

    /// Build the address→path index for `seed_hash`'s in-memory wallet, used to
    /// sign platform-address spends in `shield_from_balance`. The read guard is
    /// dropped before returning so no wallet lock is held across an await.
    fn platform_path_index(
        &self,
        seed_hash: &WalletSeedHash,
    ) -> Result<PlatformPathIndex, TaskError> {
        let wallet_arc = self.wallet_arc(seed_hash)?;
        let wallet = wallet_arc.read()?;
        Ok(PlatformPathIndex::from_wallet(&wallet, self.network))
    }

    /// Refresh the frame-safe shielded balance snapshot for `seed_hash` from the
    /// coordinator store after a confirmed operation.
    ///
    /// Keeps the UI balance current immediately after a spend, without waiting
    /// for the next `on_shielded_sync_completed` push from the 60-second sync
    /// loop. Best-effort — a failed read leaves the previous snapshot in place.
    /// Run `shield`, a shield from `seed_hash`'s Platform balance, then
    /// `sync`, the pass that reads its spend back, with the wallet's shield
    /// guard held across both: until the pass lands, the live Platform
    /// balances still show the spent credits, so no shield Max is quoted.
    /// The guard drops on every exit, including a failed shield.
    ///
    /// The window narrows but does not close: `sync` gives up waiting after
    /// [`POST_SHIELD_ADDRESS_SYNC_WAIT`] and the guard drops with it, so a
    /// slower pass leaves the balances stale for a while longer. A shield Max
    /// quoted then can still be refused by the shield's own planner check.
    /// The guard is deliberately not held for the background pass, which has
    /// no bound.
    async fn shield_from_platform_then_sync(
        self: &Arc<Self>,
        backend: &crate::wallet_backend::WalletBackend,
        seed_hash: &WalletSeedHash,
        shield: impl std::future::Future<Output = Result<(), TaskError>>,
        sync: impl std::future::Future<Output = ()>,
    ) -> Result<(), TaskError> {
        let _shielding = backend.begin_platform_shield(seed_hash);
        shield.await?;
        self.refresh_shielded_balance_snapshot(seed_hash).await;
        sync.await;
        Ok(())
    }

    async fn refresh_shielded_balance_snapshot(self: &Arc<Self>, seed_hash: &WalletSeedHash) {
        let backend = match self.wallet_backend() {
            Ok(backend) => backend,
            Err(_) => return,
        };
        match backend.shielded_balances(seed_hash).await {
            Ok(balances) => {
                let total: u64 = balances.values().copied().sum();
                if let Ok(mut map) = self.shielded_balances.lock() {
                    map.insert(*seed_hash, total);
                }
            }
            Err(error) => {
                tracing::debug!(?error, "post-operation shielded balance refresh failed");
            }
        }
    }
}

impl AppContext {
    /// Shield `amount_duffs` from the Core wallet through `transfer`, the call
    /// that locks the sized funding and shields it. The protocol version is
    /// read before the funding is sized and again once `transfer` has
    /// finished; the result names an amount only when the two agree.
    async fn shield_from_core_with<F>(
        &self,
        seed_hash: WalletSeedHash,
        amount_duffs: u64,
        transfer: impl FnOnce(ShieldFromCoreFunding) -> F,
    ) -> Result<BackendTaskSuccessResult, TaskError>
    where
        F: Future<Output = Result<(), TaskError>>,
    {
        let (shield, version_at_sizing) = self.plan_shield_from_core(amount_duffs)?;
        transfer(shield).await?;
        let amount = shielded_amount_to_report(
            shield.shielded_credits,
            version_at_sizing,
            self.shield_from_core_protocol_version().0,
        );
        Ok(BackendTaskSuccessResult::ShieldedFromAssetLock { seed_hash, amount })
    }

    /// Size a shield of `amount_duffs` from the Core wallet, and note the
    /// number of the protocol version the fee was read from.
    pub(crate) fn plan_shield_from_core(
        &self,
        amount_duffs: u64,
    ) -> Result<(ShieldFromCoreFunding, u32), TaskError> {
        // Zero would still size a funding the network accepts under some
        // protocol versions, paying the fee to shield nothing asked for.
        validate_nonzero_amount(amount_duffs).map_err(|_| TaskError::ShieldedZeroAmount)?;
        // The lock is broadcast before Platform can refuse the shield, and an
        // older network's fee is not the one this build sizes it with.
        if let Some(verified_version) = self
            .protocol_version_info()
            .verified_version
            .filter(|version| *version < crate::sdk_wrapper::MIN_PLATFORM_VERSION.protocol_version)
        {
            return Err(TaskError::PlatformNetworkTooOld { verified_version });
        }
        let (version_at_sizing, platform_version) = self.shield_from_core_protocol_version();
        let shield = self
            .fee_estimator()
            .shield_from_core_funding(amount_duffs, platform_version)
            .map_err(|e| TaskError::AssetLockNetworkFeeUnavailable {
                source_error: Box::new(SdkError::Protocol(*e)),
            })?;
        Ok((shield, version_at_sizing))
    }
}

/// The shielded amount to report once a shield from the Core wallet has gone
/// through. The transfer works its fee out again while it runs and does not
/// return what it shielded. The version only ever moves forward, so the same
/// version before and after means the transfer used the fee the prediction
/// did; otherwise there is no figure the app can vouch for.
fn shielded_amount_to_report(
    predicted_credits: u64,
    version_at_sizing: u32,
    version_after: u32,
) -> Option<u64> {
    (version_after == version_at_sizing).then_some(predicted_credits)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend_task::BackendTask;
    use crate::backend_task::TaskResult;
    use crate::context::test_support::test_app_context;
    use crate::utils::egui_mpsc::SenderAsync;
    use dash_sdk::dpp::data_contract::accessors::v0::DataContractV0Getters;
    use dash_sdk::platform::DataContract;

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn mcp_style_direct_dispatch_rejects_unavailable_shielded_write() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let ctx = test_app_context(tmp.path());
        assert!(FeatureGate::Shielded.is_available(&ctx));
        assert!(!FeatureGate::ShieldedOperations.is_available(&ctx));

        let (tx, _rx) = tokio::sync::mpsc::channel::<TaskResult>(32);
        let sender = SenderAsync::new(tx, egui::Context::default());
        let task = BackendTask::ShieldedTask(ShieldedTask::ShieldFromAssetLock {
            seed_hash: WalletSeedHash::default(),
            amount_duffs: 1,
        });

        let result = ctx.run_backend_task(task, sender).await;

        assert!(
            matches!(&result, Err(TaskError::ShieldedOperationsRoleUnavailable)),
            "a direct backend dispatch must reject unsupported shielded writes before moving funds: {result:?}"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn shielded_handler_reports_role_gate_before_touching_the_backend() {
        use crate::sdk_wrapper::MIN_PLATFORM_VERSION;

        let tmp = tempfile::tempdir().expect("tempdir");
        let ctx = test_app_context(tmp.path());
        crate::context::test_support::prove_protocol_version(
            &ctx,
            MIN_PLATFORM_VERSION.protocol_version,
        );
        assert!(!FeatureGate::ShieldedOperations.is_available(&ctx));
        assert!(ctx.wallet_backend().is_err(), "precondition");

        let result = ctx
            .run_shielded_task(ShieldedTask::ShieldFromAssetLock {
                seed_hash: WalletSeedHash::default(),
                amount_duffs: 1,
            })
            .await;

        assert!(
            matches!(&result, Err(TaskError::ShieldedOperationsRoleUnavailable)),
            "the handler must explain that the user's role blocks shielded operations: {result:?}"
        );
        assert!(
            ctx.wallet_backend().is_err(),
            "the role gate must return before the handler touches the wallet backend"
        );
    }

    /// The shielded pre-check in `run_backend_task` refuses an unavailable
    /// shielded write *before* `ensure_wallet_backend` wires the backend — which
    /// would otherwise materialize seeds, register upstream, and bind Orchard for
    /// every loaded wallet just to run an op the app refuses. A wired backend
    /// after a rejected dispatch proves the pre-check ran too late.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn shielded_pre_check_refuses_without_wiring_the_wallet_backend() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let ctx = test_app_context(tmp.path());
        assert!(!FeatureGate::ShieldedOperations.is_available(&ctx));
        assert!(
            ctx.wallet_backend().is_err(),
            "precondition: the wallet backend is not wired before dispatch"
        );

        let (tx, _rx) = tokio::sync::mpsc::channel::<TaskResult>(32);
        let sender = SenderAsync::new(tx, egui::Context::default());
        let task = BackendTask::ShieldedTask(ShieldedTask::ShieldFromAssetLock {
            seed_hash: WalletSeedHash::default(),
            amount_duffs: 1,
        });

        let result = ctx.run_backend_task(task, sender).await;

        assert!(
            matches!(&result, Err(TaskError::ShieldedOperationsRoleUnavailable)),
            "the pre-check must reject the shielded write: {result:?}"
        );
        assert!(
            ctx.wallet_backend().is_err(),
            "the shielded pre-check must return before ensure_wallet_backend wires the backend"
        );
    }

    /// The predicted amount is what upstream shields only while the protocol
    /// version stays the one the fee was read from.
    #[test]
    fn shield_from_core_reports_the_amount_when_the_version_did_not_move() {
        assert_eq!(
            shielded_amount_to_report(100_000_000, 14, 14),
            Some(100_000_000)
        );
    }

    /// The transfer works the fee out again while it runs. When the version
    /// moved in between, the app cannot tell which fee was used, so it must
    /// not name a figure.
    #[test]
    fn shield_from_core_reports_no_amount_when_the_version_moved() {
        assert_eq!(shielded_amount_to_report(100_000_000, 14, 15), None);
    }

    /// The transfer runs on the wallet backend's connection, which keeps its
    /// own protocol version once the app's connection has been rebuilt. The
    /// funding must be sized with the backend's version, even after the app
    /// connection upgrades to another supported version.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn shield_from_core_is_sized_with_the_wallet_backend_version() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let ctx = test_app_context(tmp.path());
        let (tx, _rx) = tokio::sync::mpsc::channel::<TaskResult>(32);
        ctx.ensure_wallet_backend(SenderAsync::new(tx, egui::Context::default()))
            .await
            .expect("wallet backend");
        let backend = ctx.wallet_backend().expect("wallet backend");
        assert_eq!(backend.sdk().protocol_version_number(), 14);

        let pv15 = dash_sdk::dpp::version::PlatformVersion::get(15).expect("PV15");
        ctx.sdk.store(Arc::new(
            dash_sdk::SdkBuilder::new_mock()
                .with_version(pv15)
                .build()
                .expect("mock sdk"),
        ));

        let (shield, version_at_sizing) = ctx.plan_shield_from_core(100_000).expect("known fee");

        assert_eq!(version_at_sizing, 14);
        assert_eq!(shield.lock_duffs, 100_000 + 164_140);
        assert_eq!(shield.shielded_credits, 100_000_000);
    }

    /// The shield guard is held from before the shield until the post-spend
    /// sync pass returns: the key moves when the shield opens, stays put
    /// through the sync, and moves again only once the sync is done.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn shield_from_platform_holds_the_shield_guard_through_the_sync_pass() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let (ctx, backend) = ctx_with_backend(tmp.path()).await;
        let seed_hash: WalletSeedHash = [0x5e; 32];
        let before = backend.platform_shield_quote_revision(&seed_hash);
        let during_shield = std::sync::Mutex::new(None);
        let during_sync = std::sync::Mutex::new(None);

        ctx.shield_from_platform_then_sync(
            &backend,
            &seed_hash,
            async {
                *during_shield.lock().expect("lock") =
                    Some(backend.platform_shield_quote_revision(&seed_hash));
                Ok(())
            },
            async {
                *during_sync.lock().expect("lock") =
                    Some(backend.platform_shield_quote_revision(&seed_hash));
            },
        )
        .await
        .expect("shield");
        let after = backend.platform_shield_quote_revision(&seed_hash);

        let during_shield = during_shield
            .into_inner()
            .expect("lock")
            .expect("shield ran");
        let during_sync = during_sync.into_inner().expect("lock").expect("sync ran");
        assert_ne!(during_shield, before, "the guard opens before the shield");
        assert_eq!(
            during_sync, during_shield,
            "the guard is still open in the sync"
        );
        assert_ne!(after, during_sync, "the guard closes after the sync");
    }

    /// A failed shield skips the sync and still closes the guard.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_failed_shield_from_platform_closes_the_shield_guard() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let (ctx, backend) = ctx_with_backend(tmp.path()).await;
        let seed_hash: WalletSeedHash = [0x5f; 32];
        let during_shield = std::sync::Mutex::new(None);
        let synced = std::sync::atomic::AtomicBool::new(false);

        let result = ctx
            .shield_from_platform_then_sync(
                &backend,
                &seed_hash,
                async {
                    *during_shield.lock().expect("lock") =
                        Some(backend.platform_shield_quote_revision(&seed_hash));
                    Err(TaskError::WalletLocked)
                },
                async { synced.store(true, std::sync::atomic::Ordering::SeqCst) },
            )
            .await;

        assert!(matches!(result, Err(TaskError::WalletLocked)), "{result:?}");
        assert!(!synced.load(std::sync::atomic::Ordering::SeqCst));
        let during_shield = during_shield
            .into_inner()
            .expect("lock")
            .expect("shield ran");
        assert_ne!(
            backend.platform_shield_quote_revision(&seed_hash),
            during_shield,
            "the guard closes when the shield fails"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn permanent_shielded_withdrawal_refused_before_wallet_access() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let (ctx, backend) = ctx_with_mock_backend(tmp.path()).await;
        let address = dash_sdk::dpp::dashcore::Address::p2pkh(
            &dash_sdk::dpp::dashcore::PublicKey::from_slice(&[
                2, 121, 190, 102, 126, 249, 220, 187, 172, 85, 160, 98, 149, 206, 135, 11, 7, 2,
                155, 252, 219, 45, 206, 40, 217, 89, 242, 129, 91, 22, 248, 23, 152,
            ])
            .expect("public generator point"),
            ctx.network,
        );
        let result = ctx
            .run_shielded_task_inner(
                ShieldedTask::ShieldedWithdrawal {
                    seed_hash: WalletSeedHash::default(),
                    amount: 1,
                    to_core_address: address,
                },
                &backend,
            )
            .await;
        assert!(
            matches!(
                result,
                Err(TaskError::ShieldedWithdrawalBelowMinimum { .. })
            ),
            "{result:?}"
        );
    }

    /// A context whose wallet backend runs on protocol 14.
    async fn ctx_with_backend(
        dir: &std::path::Path,
    ) -> (Arc<AppContext>, Arc<crate::wallet_backend::WalletBackend>) {
        let ctx = test_app_context(dir);
        let (tx, _rx) = tokio::sync::mpsc::channel::<TaskResult>(32);
        ctx.ensure_wallet_backend(SenderAsync::new(tx, egui::Context::default()))
            .await
            .expect("wallet backend");
        let backend = ctx.wallet_backend().expect("wallet backend");
        assert_eq!(backend.sdk().protocol_version_number(), 14);
        (ctx, backend)
    }

    /// A context whose wallet backend runs on a mock connection at protocol 14
    /// that answers the DPNS-contract fetch, so a test can move the backend's
    /// version mid-transfer ([`network_raises_protocol_version`]).
    async fn ctx_with_mock_backend(
        dir: &std::path::Path,
    ) -> (Arc<AppContext>, Arc<crate::wallet_backend::WalletBackend>) {
        let ctx = test_app_context(dir);
        let mut sdk = crate::context::test_support::mock_sdk_at_for(&ctx, 14);
        let dpns = ctx.dpns_contract();
        sdk.mock()
            .expect_fetch(dpns.id(), Some(DataContract::clone(&dpns)))
            .await
            .expect("register DPNS contract response");
        ctx.sdk.store(Arc::new(sdk));
        let (tx, _rx) = tokio::sync::mpsc::channel::<TaskResult>(32);
        ctx.ensure_wallet_backend(SenderAsync::new(tx, egui::Context::default()))
            .await
            .expect("wallet backend");
        let backend = ctx.wallet_backend().expect("wallet backend");
        assert_eq!(backend.sdk().protocol_version_number(), 14);
        (ctx, backend)
    }

    /// Have the network move `sdk` past protocol 14, the way a response from
    /// the network does: a fetch answered by the mock raises the version the
    /// SDK builds transitions at (to the newest this build defines).
    async fn network_raises_protocol_version(ctx: &AppContext, sdk: &dash_sdk::Sdk) {
        use dash_sdk::platform::Fetch;
        DataContract::fetch(sdk, ctx.dpns_contract().id())
            .await
            .expect("mocked DPNS contract fetch");
        assert!(sdk.protocol_version_number() > 14, "the version moved");
    }

    /// The version moves while the transfer is under way, and the transfer
    /// then completes: the task must still succeed, and must not name an
    /// amount it sized under the earlier version.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn shield_from_core_task_succeeds_without_an_amount_when_the_version_moves_mid_transfer()
    {
        let tmp = tempfile::tempdir().expect("tempdir");
        let (ctx, backend) = ctx_with_mock_backend(tmp.path()).await;
        let seed_hash = WalletSeedHash::default();

        let result = ctx
            .shield_from_core_with(seed_hash, 100_000, async |funding| {
                assert_eq!(funding.lock_duffs, 100_000 + 164_140);
                network_raises_protocol_version(&ctx, backend.sdk()).await;
                Ok(())
            })
            .await;

        assert!(
            matches!(
                &result,
                Ok(BackendTaskSuccessResult::ShieldedFromAssetLock { seed_hash: reported, amount: None })
                    if *reported == seed_hash
            ),
            "got {result:?}"
        );
    }

    /// With the version unchanged across the transfer the task reports what
    /// was shielded at that version's fee.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn shield_from_core_task_reports_the_amount_when_the_version_holds() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let (ctx, _backend) = ctx_with_backend(tmp.path()).await;
        let seed_hash = WalletSeedHash::default();

        let result = ctx
            .shield_from_core_with(seed_hash, 100_000, async |_funding| Ok(()))
            .await;

        assert!(
            matches!(
                &result,
                Ok(BackendTaskSuccessResult::ShieldedFromAssetLock {
                    amount: Some(100_000_000),
                    ..
                })
            ),
            "got {result:?}"
        );
    }

    /// A transfer that fails stays a failure.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn shield_from_core_task_keeps_a_failed_transfer_a_failure() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let (ctx, _backend) = ctx_with_backend(tmp.path()).await;

        let result = ctx
            .shield_from_core_with(WalletSeedHash::default(), 100_000, async |_funding| {
                Err(TaskError::ShieldedNotBound)
            })
            .await;

        assert!(
            matches!(&result, Err(TaskError::ShieldedNotBound)),
            "got {result:?}"
        );
    }

    /// A network proved older than the supported minimum is refused before
    /// the Core asset lock is sized or broadcast.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn shield_from_core_refuses_a_network_proved_below_the_minimum() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let ctx = test_app_context(tmp.path());
        let old_version = crate::sdk_wrapper::MIN_PLATFORM_VERSION.protocol_version - 1;
        crate::context::test_support::prove_protocol_version(&ctx, old_version);
        let transfer_started = std::sync::atomic::AtomicBool::new(false);

        let result = ctx
            .shield_from_core_with(WalletSeedHash::default(), 100_000, async |_funding| {
                transfer_started.store(true, std::sync::atomic::Ordering::SeqCst);
                Ok(())
            })
            .await;

        assert!(
            matches!(
                &result,
                Err(TaskError::PlatformNetworkTooOld { verified_version })
                    if *verified_version == old_version
            ),
            "got {result:?}"
        );
        assert!(
            !transfer_started.load(std::sync::atomic::Ordering::SeqCst),
            "an older network must not reach the asset lock"
        );
    }

    /// Run a zero shield through the task and require that it is refused
    /// without the transfer ever being started.
    async fn assert_zero_shield_is_refused(ctx: &AppContext) {
        let transfer_started = std::sync::atomic::AtomicBool::new(false);
        let result = ctx
            .shield_from_core_with(WalletSeedHash::default(), 0, async |_funding| {
                transfer_started.store(true, std::sync::atomic::Ordering::SeqCst);
                Ok(())
            })
            .await;

        assert!(
            matches!(&result, Err(TaskError::ShieldedZeroAmount)),
            "got {result:?}"
        );
        assert!(
            !transfer_started.load(std::sync::atomic::Ordering::SeqCst),
            "a zero shield must not reach the transfer"
        );
    }

    /// A zero shield is refused before the transfer on every supported version.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn shield_from_core_task_refuses_a_zero_amount_before_the_transfer() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let (ctx, _backend) = ctx_with_backend(tmp.path()).await;
        assert_zero_shield_is_refused(&ctx).await;
        let tmp = tempfile::tempdir().expect("tempdir");
        let ctx = test_app_context(tmp.path());
        crate::context::test_support::set_sdk_protocol_version(&ctx, 15);
        assert_zero_shield_is_refused(&ctx).await;
    }
}
