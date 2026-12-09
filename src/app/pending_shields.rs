use crate::backend_task::{BackendTask, shielded::ShieldedTask};
use crate::context::AppContext;
use crate::model::wallet::WalletSeedHash;
use crate::ui::{
    MessageType,
    components::{BannerHandle, MessageBanner},
};
use dash_sdk::dpp::dashcore::OutPoint;
use std::collections::BTreeMap;

#[derive(Default)]
pub(super) struct PendingShields {
    runs: BTreeMap<u64, (dash_sdk::dpp::dashcore::Network, String)>,
    network: Option<dash_sdk::dpp::dashcore::Network>,
    offers: BTreeMap<String, (WalletSeedHash, OutPoint, Option<BannerHandle>, bool)>,
}

impl PendingShields {
    fn completion_route(
        network: dash_sdk::dpp::dashcore::Network,
        active: dash_sdk::dpp::dashcore::Network,
    ) -> super::request_routing::ResultRoute {
        if network != active {
            super::request_routing::ResultRoute::PreviousNetwork(None)
        } else {
            super::request_routing::ResultRoute::ClosedOwner
        }
    }

    fn complete(&mut self, id: &str, failed: bool) {
        if let Some((_, _, handle, _)) = self.offers.get_mut(id)
            && let Some(handle) = handle.take()
        {
            handle.clear();
        }
        if failed {
            self.offers.remove(id);
        }
    }

    pub(super) fn settle(
        &mut self,
        result: &crate::backend_task::TaskResult,
        active: dash_sdk::dpp::dashcore::Network,
    ) -> Option<super::request_routing::ResultRoute> {
        use crate::backend_task::TaskResult;
        let (context, failed) = match result {
            TaskResult::Success { context, .. } => (context, false),
            TaskResult::Error { context, .. } => (context, true),
            _ => return None,
        };
        if let Some(request) = context.interim_request() {
            let (network, _) = self.runs.get(&request.dispatch_id()?)?;
            return Some(Self::completion_route(*network, active));
        }
        let (network, id) = self.runs.remove(&context.dispatch_id()?)?;
        self.complete(&id, failed);
        Some(Self::completion_route(network, active))
    }

    pub(super) fn update(
        &mut self,
        ctx: &egui::Context,
        app: &AppContext,
    ) -> Vec<(BackendTask, crate::backend_task::BackendTaskContext)> {
        if self.network != Some(app.network) {
            for (_, (_, _, handle, _)) in std::mem::take(&mut self.offers) {
                if let Some(handle) = handle {
                    handle.clear();
                }
            }
            self.network = Some(app.network);
        }
        let Ok(backend) = app.wallet_backend() else {
            return vec![];
        };
        let fee = app
            .fee_estimator()
            .estimate_shield_from_core_fees_duffs(app.shield_from_core_protocol_version().1)
            .ok()
            .map(|fees| fees.0);
        let snapshot = backend.pending_shields();
        self.offers.retain(|_, (seed, out_point, handle, _)| {
            let present = snapshot
                .iter()
                .any(|(s, pending)| s == seed && pending.out_point == *out_point);
            if !present && let Some(handle) = handle.take() {
                handle.clear();
            }
            present
        });
        for (seed, pending) in snapshot {
            let id = format!(
                "pending-shield:{}:{}:{}",
                app.network,
                hex::encode(seed),
                pending.out_point
            );
            self.offer(
                ctx,
                id,
                seed,
                &pending,
                fee,
                crate::context::feature_gate::FeatureGate::ShieldedOperations.is_available(app),
            );
        }
        let mut tasks = Vec::new();
        while let Some(id) =
            MessageBanner::take_action_matching(ctx, |id| id.starts_with("pending-shield:"))
        {
            if let Some(task) = self.activate(
                ctx,
                &id,
                crate::context::feature_gate::FeatureGate::ShieldedOperations.is_available(app),
            ) {
                let context =
                    crate::backend_task::BackendTaskContext::for_dispatch_on(&task, app.network);
                if let Some(dispatch_id) = context.dispatch_id() {
                    self.runs.insert(dispatch_id, (app.network, id));
                }
                tasks.push((task, context));
            }
        }
        tasks
    }

    fn offer(
        &mut self,
        ctx: &egui::Context,
        id: String,
        seed: WalletSeedHash,
        pending: &crate::model::pending_shield::PendingShield,
        fee: Option<u64>,
        available: bool,
    ) {
        if self.runs.values().any(|(_, running_id)| running_id == &id) {
            let live = self
                .offers
                .get(&id)
                .and_then(|(_, _, handle, _)| handle.as_ref())
                .is_some_and(BannerHandle::is_live);
            if !live && MessageBanner::has_capacity(ctx) {
                let progress = MessageBanner::set_global(
                    ctx,
                    "Shielding is in progress. Please wait.",
                    MessageType::Info,
                );
                progress.with_elapsed();
                self.offers
                    .insert(id, (seed, pending.out_point, Some(progress), true));
            }
            return;
        }
        if !available {
            if self
                .offers
                .get(&id)
                .is_some_and(|(_, _, _, running)| !running)
                && let Some((_, _, Some(handle), _)) = self.offers.remove(&id)
            {
                handle.clear();
            }
            return;
        }
        let needs_offer = match self.offers.get(&id) {
            None => true,
            Some((_, _, Some(handle), false)) => handle.was_evicted(),
            _ => false,
        };
        if needs_offer && MessageBanner::has_capacity(ctx) {
            let handle =
                MessageBanner::set_global(ctx, pending.banner_text(fee), MessageType::Info);
            handle.with_action("Finish shielding", &id);
            handle.disable_auto_dismiss();
            self.offers
                .insert(id, (seed, pending.out_point, Some(handle), false));
        }
    }

    fn activate(&mut self, ctx: &egui::Context, id: &str, available: bool) -> Option<BackendTask> {
        if !available || self.runs.values().any(|(_, running_id)| running_id == id) {
            return None;
        }
        let (seed_hash, out_point, handle, running) = self.offers.get_mut(id)?;
        if *running {
            return None;
        }
        *running = true;
        let old_text = handle
            .as_ref()
            .and_then(BannerHandle::text)
            .unwrap_or_default();
        let progress = MessageBanner::replace_global(
            ctx,
            old_text,
            "Shielding is in progress. Please wait.",
            MessageType::Info,
        );
        progress.with_elapsed();
        *handle = Some(progress);
        Some(BackendTask::ShieldedTask(ShieldedTask::ResumeAssetLock {
            seed_hash: *seed_hash,
            out_point: *out_point,
        }))
    }
}

#[cfg(feature = "testing")]
impl super::AppState {
    pub fn test_pending_shield_dispatch(&mut self) -> crate::backend_task::BackendTaskContext {
        let network = self.current_app_context().network;
        let task = BackendTask::ShieldedTask(ShieldedTask::ResumeAssetLock {
            seed_hash: [0; 32],
            out_point: OutPoint::null(),
        });
        let context = crate::backend_task::BackendTaskContext::for_dispatch_on(&task, network);
        self.pending_shields
            .runs
            .insert(context.dispatch_id().unwrap(), (network, "test".into()));
        context
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn pending() -> crate::model::pending_shield::PendingShield {
        crate::model::pending_shield::PendingShield {
            out_point: OutPoint::null(),
            amount_duffs: 100_000_000,
            recipient: [0; 43],
        }
    }

    #[test]
    fn pending_shield_role_change_withholds_offer_and_activation() {
        let dir = tempfile::tempdir().unwrap();
        let app = crate::context::test_support::test_app_context(dir.path());
        let ctx = egui::Context::default();
        let mut offers = PendingShields::default();
        let available =
            || crate::context::feature_gate::FeatureGate::ShieldedOperations.is_available(&app);
        app.set_user_role(crate::model::user_role::UserRole::Developer);
        offers.offer(&ctx, "role".into(), [0; 32], &pending(), None, available());
        assert!(MessageBanner::has_global(&ctx));
        app.set_user_role(crate::model::user_role::UserRole::Everyday);
        assert!(offers.activate(&ctx, "role", available()).is_none());
        offers.offer(&ctx, "role".into(), [0; 32], &pending(), None, available());
        assert!(!MessageBanner::has_global(&ctx));
        app.set_user_role(crate::model::user_role::UserRole::Developer);
        offers.offer(&ctx, "role".into(), [0; 32], &pending(), None, available());
        assert!(offers.activate(&ctx, "role", available()).is_some());
    }

    #[test]
    fn pending_shield_running_restores_after_network_return() {
        restore_running(false);
    }

    #[test]
    fn pending_shield_running_restores_after_eviction() {
        restore_running(true);
    }

    fn restore_running(evict: bool) {
        let ctx = egui::Context::default();
        let mut offers = PendingShields::default();
        offers.offer(&ctx, "run".into(), [0; 32], &pending(), None, true);
        assert!(offers.activate(&ctx, "run", true).is_some());
        offers
            .runs
            .insert(1, (dash_sdk::dpp::dashcore::Network::Testnet, "run".into()));
        if evict {
            for n in 0..5 {
                MessageBanner::set_global(&ctx, format!("Other {n}"), MessageType::Info);
            }
        } else {
            for (_, (_, _, handle, _)) in std::mem::take(&mut offers.offers) {
                handle.unwrap().clear();
            }
        }
        MessageBanner::clear_all_global(&ctx);
        offers.offer(&ctx, "run".into(), [0; 32], &pending(), None, true);
        assert!(MessageBanner::has_global(&ctx));
        assert_eq!(
            offers.offers["run"].2.as_ref().unwrap().text().as_deref(),
            Some("Shielding is in progress. Please wait.")
        );
        assert!(offers.activate(&ctx, "run", true).is_none());
        assert_eq!(offers.runs.len(), 1);
    }

    #[tokio::test]
    async fn pending_shield_wallet_removal_drops_banner_and_offer() {
        let dir = tempfile::tempdir().unwrap();
        let app = crate::context::test_support::wired_test_app_context(dir.path()).await;
        let ctx = egui::Context::default();
        let mut offers = PendingShields {
            network: Some(app.network),
            ..Default::default()
        };
        let pending = crate::model::pending_shield::PendingShield {
            out_point: OutPoint::null(),
            amount_duffs: 100_000_000,
            recipient: [0; 43],
        };
        offers.offer(&ctx, "removed".into(), [1; 32], &pending, None, true);
        let handle = offers.offers["removed"].2.clone().unwrap();
        assert!(handle.is_live());
        app.wallet_backend()
            .unwrap()
            .forget_wallet_local_state(&[1; 32], None)
            .unwrap();
        assert!(offers.update(&ctx, &app).is_empty());
        assert!(!handle.is_live());
        assert!(offers.activate(&ctx, "removed", true).is_none());
        assert!(offers.update(&ctx, &app).is_empty());
        assert!(offers.offers.is_empty());
    }

    #[test]
    fn pending_shield_resume_shows_progress_until_completion() {
        for failed in [false, true] {
            let ctx = egui::Context::default();
            let mut offers = PendingShields::default();
            let pending = crate::model::pending_shield::PendingShield {
                out_point: OutPoint::null(),
                amount_duffs: 100_000_000,
                recipient: [0; 43],
            };
            offers.offer(&ctx, "progress".into(), [0; 32], &pending, None, true);
            assert!(offers.activate(&ctx, "progress", true).is_some());
            assert!(offers.activate(&ctx, "progress", true).is_none());
            // Leave the dispatched operation pending across reconciliation frames.
            for _ in 0..3 {
                offers.offer(&ctx, "progress".into(), [0; 32], &pending, None, true);
                assert!(
                    MessageBanner::has_global(&ctx),
                    "Pending shielding must show progress"
                );
            }
            let progress = offers.offers["progress"].2.clone().unwrap();
            assert_eq!(
                progress.text().as_deref(),
                Some("Shielding is in progress. Please wait.")
            );
            offers.complete("progress", failed);
            assert!(!progress.is_live());
            offers.offer(&ctx, "progress".into(), [0; 32], &pending, None, true);
            if failed {
                assert!(offers.offers["progress"].2.as_ref().unwrap().is_live());
                assert!(offers.activate(&ctx, "progress", true).is_some());
            } else {
                assert!(!MessageBanner::has_global(&ctx));
                assert!(offers.activate(&ctx, "progress", true).is_none());
            }
        }
    }

    #[test]
    fn pending_shield_completion_does_not_deliver_to_another_form() {
        use super::super::request_routing::ScreenOwner;
        use dash_sdk::dpp::dashcore::Network;
        let visible = ScreenOwner::Root(crate::ui::RootScreenType::RootScreenIdentityHub);
        assert!(
            !PendingShields::completion_route(Network::Testnet, Network::Testnet)
                .delivers_to(visible, visible)
        );
    }

    #[test]
    fn pending_shield_failure_restores_retry_banner() {
        let ctx = egui::Context::default();
        let mut offers = PendingShields::default();
        let pending = crate::model::pending_shield::PendingShield {
            out_point: OutPoint::null(),
            amount_duffs: 100_000_000,
            recipient: [0; 43],
        };
        offers.offer(&ctx, "retry".into(), [0; 32], &pending, None, true);
        assert!(offers.activate(&ctx, "retry", true).is_some());
        assert!(offers.activate(&ctx, "retry", true).is_none());
        let task = BackendTask::None;
        let context = crate::backend_task::BackendTaskContext::for_dispatch(&task);
        offers.runs.insert(
            context.dispatch_id().unwrap(),
            (dash_sdk::dpp::dashcore::Network::Testnet, "retry".into()),
        );
        let result = crate::backend_task::TaskResult::Error {
            context,
            error: crate::backend_task::error::TaskError::DataContractNotFound,
        };
        assert!(
            offers
                .settle(&result, dash_sdk::dpp::dashcore::Network::Testnet)
                .is_some()
        );
        offers.offer(&ctx, "retry".into(), [0; 32], &pending, None, true);
        assert!(
            offers.offers["retry"]
                .2
                .as_ref()
                .is_some_and(|h| h.is_live())
        );
        assert!(offers.activate(&ctx, "retry", true).is_some());
    }

    #[test]
    fn pending_shield_banners_wait_for_space_without_losing_or_redisplaying_dismissed_locks() {
        let ctx = egui::Context::default();
        let mut offers = PendingShields::default();
        let offer_all = |offers: &mut PendingShields| {
            for vout in 0..6 {
                let mut out_point = OutPoint::null();
                out_point.vout = vout;
                let pending = crate::model::pending_shield::PendingShield {
                    out_point,
                    amount_duffs: 100_000_000,
                    recipient: [0; 43],
                };
                offers.offer(&ctx, vout.to_string(), [0; 32], &pending, None, true);
            }
        };
        offer_all(&mut offers);
        assert_eq!(offers.offers.len(), 5);
        let first = offers.offers["0"].2.as_ref().unwrap();
        assert!(first.is_live());
        MessageBanner::clear_global_message(&ctx, first.text().unwrap());
        offer_all(&mut offers);
        assert!(!offers.offers["0"].2.as_ref().unwrap().is_live());
        assert!(offers.offers["5"].2.as_ref().unwrap().is_live());
    }

    /// Click the only offer, run its resume and settle the failure, then
    /// re-render; returns whether the offer came back.
    async fn offer_after_failed_click(
        app: &std::sync::Arc<AppContext>,
        change: impl AsyncFnOnce(&crate::wallet_backend::WalletBackend),
    ) -> bool {
        let ctx = egui::Context::default();
        let mut offers = PendingShields::default();
        assert!(offers.update(&ctx, app).is_empty());
        let id = offers.offers.keys().next().cloned().expect("offer shown");
        let backend = app.wallet_backend().unwrap();
        change(backend.as_ref()).await;
        let task = offers.activate(&ctx, &id, true).expect("click dispatches");
        let BackendTask::ShieldedTask(ShieldedTask::ResumeAssetLock {
            seed_hash,
            out_point,
        }) = task.clone()
        else {
            panic!("unexpected task {task:?}");
        };
        let context = crate::backend_task::BackendTaskContext::for_dispatch_on(&task, app.network);
        offers
            .runs
            .insert(context.dispatch_id().unwrap(), (app.network, id.clone()));
        let error = backend
            .resume_pending_shield(seed_hash, out_point)
            .await
            .expect_err("an offline resume cannot finish");
        let result = crate::backend_task::TaskResult::Error { context, error };
        assert!(offers.settle(&result, app.network).is_some());
        for _ in 0..2 {
            assert!(offers.update(&ctx, app).is_empty());
        }
        offers
            .offers
            .get(&id)
            .and_then(|(_, _, handle, _)| handle.as_ref())
            .is_some_and(BannerHandle::is_live)
    }

    async fn interrupted_shield_app(
        dir: &std::path::Path,
    ) -> (
        std::sync::Arc<AppContext>,
        WalletSeedHash,
        platform_wallet::wallet::asset_lock::tracked::TrackedAssetLock,
    ) {
        let app = crate::context::test_support::wired_test_app_context(dir).await;
        app.set_user_role(crate::model::user_role::UserRole::Developer);
        let lock = crate::wallet_backend::interrupted_shield_lock(0);
        let (seed_hash, _) = crate::wallet_backend::wallet_with_interrupted_shields(
            &app,
            std::slice::from_ref(&lock),
        )
        .await;
        (app, seed_hash, lock)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn pending_shield_offer_is_gone_after_the_wallet_spent_its_lock() {
        let dir = tempfile::tempdir().unwrap();
        let (app, seed_hash, mut lock) = interrupted_shield_app(dir.path()).await;
        lock.status = platform_wallet::wallet::asset_lock::tracked::AssetLockStatus::Consumed;
        let back = offer_after_failed_click(&app, async |backend| {
            backend
                .put_tracked_asset_lock_for_test(&seed_hash, lock)
                .await;
        })
        .await;
        assert!(
            !back,
            "a lock the wallet spent itself must not be offered again"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn pending_shield_offer_is_gone_after_its_lock_is_untracked() {
        let dir = tempfile::tempdir().unwrap();
        let (app, seed_hash, lock) = interrupted_shield_app(dir.path()).await;
        let back = offer_after_failed_click(&app, async |backend| {
            backend
                .drop_tracked_asset_lock_for_test(&seed_hash, lock.out_point)
                .await;
        })
        .await;
        assert!(!back, "an untracked lock must not be offered again");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn pending_shield_offer_returns_after_an_unauthenticated_already_consumed_report() {
        let dir = tempfile::tempdir().unwrap();
        let (app, seed_hash, mut lock) = interrupted_shield_app(dir.path()).await;
        // The wallet records Platform's unproven report as consumption unknown.
        lock.status =
            platform_wallet::wallet::asset_lock::tracked::AssetLockStatus::RecoveredFromChain;
        let back = offer_after_failed_click(&app, async |backend| {
            backend
                .put_tracked_asset_lock_for_test(&seed_hash, lock)
                .await;
        })
        .await;
        assert!(back, "an unproven report must keep the offer");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn pending_shield_offer_returns_after_its_wallet_cannot_be_read() {
        let dir = tempfile::tempdir().unwrap();
        let (app, seed_hash, _) = interrupted_shield_app(dir.path()).await;
        let back = offer_after_failed_click(&app, async |backend| {
            backend.unload_wallet_state_for_test(&seed_hash).await;
        })
        .await;
        assert!(back, "a failed read must keep the offer");
    }

    #[test]
    fn pending_shield_click_dispatches_exact_outpoint_once() {
        let ctx = egui::Context::default();
        let mut offers = PendingShields::default();
        let out_point = OutPoint::null();
        offers
            .offers
            .insert("test".into(), ([0; 32], out_point, None, false));
        assert!(
            matches!(offers.activate(&ctx, "test", true), Some(BackendTask::ShieldedTask(ShieldedTask::ResumeAssetLock { seed_hash: actual_seed, out_point: actual })) if actual == out_point && actual_seed == [0; 32])
        );
        assert!(offers.activate(&ctx, "test", true).is_none());
    }
}
