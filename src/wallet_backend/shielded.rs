//! Shielded-pool (Orchard) operations on [`WalletBackend`].
//!
//! `platform-wallet` is always built with the `shielded` Cargo feature in
//! DET (added in Phase A).  No DET-level opt-out exists, so these methods
//! are unconditionally available.  The fund-moving ops and reads consumed by
//! `run_shielded_task` / `ensure_shielded_bound` are wired (Phase D); the
//! activity/notes list reads remain `#[allow(dead_code)]` until the Phase-F
//! upstream-coordinator read path lands.

use crate::backend_task::error::{BackendTaskJoinError, TaskError};
use crate::model::wallet::WalletSeedHash;
use std::sync::Arc;

use super::{
    DetPlatformSigner, DetSigner, PlatformPathIndex, SecretPlaintext, WalletBackend,
    map_shielded_op_error, shield_capacity_exceeded_error,
};

/// Borrow the 64-byte HD seed from a resolved secret session for a shielded
/// spend. Upstream re-derives the Orchard spend keyset from this seed on every
/// `shielded_*_to` call.
///
/// A resolved secret that is not an HD seed indicates inconsistent wallet
/// structure and maps to [`TaskError::WalletStateInconsistent`]. This is
/// distinct from the protected-wallet path: `with_secret_session` prompts for
/// that wallet, and a dismissed or headless prompt surfaces as
/// [`TaskError::SecretPromptCancelled`] / [`TaskError::SecretPromptUnavailable`].
fn hd_seed_for_shielded_spend<'a>(
    plaintext: &'a SecretPlaintext<'_>,
) -> Result<&'a [u8; 64], TaskError> {
    plaintext
        .expose_hd_seed()
        .ok_or(TaskError::WalletStateInconsistent)
}

type PendingShieldKey = (WalletSeedHash, dash_sdk::dpp::dashcore::OutPoint);
struct PendingShieldClaim<'a> {
    runs: &'a std::sync::Mutex<std::collections::BTreeSet<PendingShieldKey>>,
    key: PendingShieldKey,
}
impl<'a> PendingShieldClaim<'a> {
    fn new(
        runs: &'a std::sync::Mutex<std::collections::BTreeSet<PendingShieldKey>>,
        key: PendingShieldKey,
    ) -> Option<Self> {
        let inserted = runs.lock().unwrap_or_else(|e| e.into_inner()).insert(key);
        inserted.then(|| Self { runs, key })
    }
}
impl Drop for PendingShieldClaim<'_> {
    fn drop(&mut self) {
        self.runs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.key);
    }
}

impl WalletBackend {
    /// Snapshot of interrupted shields discovered after Orchard binding.
    pub(crate) fn pending_shields(
        &self,
    ) -> Vec<(WalletSeedHash, crate::model::pending_shield::PendingShield)> {
        self.inner
            .pending_shields
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .map(|((seed, _), pending)| (*seed, pending.clone()))
            .collect()
    }

    async fn discover_pending_shields(&self, seed_hash: &WalletSeedHash) -> Result<(), TaskError> {
        let locks = self.list_tracked_asset_locks(seed_hash).await?;
        let mut pending = self
            .inner
            .pending_shields
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        for lock in locks {
            if let Some(shield) =
                crate::model::pending_shield::PendingShield::from_lock(true, &lock)
            {
                pending
                    .entry((*seed_hash, shield.out_point))
                    .or_insert(shield);
            }
        }
        Ok(())
    }

    /// Resume only an interrupted shield discovered for this unlocked wallet.
    pub(crate) async fn resume_pending_shield(
        &self,
        seed_hash: WalletSeedHash,
        out_point: dash_sdk::dpp::dashcore::OutPoint,
    ) -> Result<(), TaskError> {
        let key = (seed_hash, out_point);
        let pending = self
            .inner
            .pending_shields
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&key)
            .cloned()
            .ok_or(TaskError::InterruptedShieldUnavailable { out_point })?;
        let _claim = PendingShieldClaim::new(&self.inner.pending_shield_runs, key)
            .ok_or(TaskError::InterruptedShieldInProgress { out_point })?;
        let current = self
            .list_tracked_asset_locks(&seed_hash)
            .await?
            .into_iter()
            .find(|lock| lock.out_point == out_point)
            .ok_or(TaskError::InterruptedShieldUnavailable { out_point })?;
        if !pending.can_resume(&current) {
            return Err(TaskError::InterruptedShieldUnavailable { out_point });
        }
        let recipient =
            dash_sdk::dpp::address_funds::OrchardAddress::from_raw_bytes(&pending.recipient)
                .map_err(|_| TaskError::ShieldedInvalidRecipientAddress)?;
        self.shield_from_asset_lock(&seed_hash, pending.funding(), recipient, 0, None)
            .await?;
        self.inner
            .pending_shields
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&key);
        Ok(())
    }

    /// Resolve the network-scoped shielded coordinator.
    ///
    /// Returns `ShieldedNotConfigured` when `configure_shielded` was not called
    /// during backend construction (should never happen in practice — it is
    /// called unconditionally in `WalletBackend::new`).
    async fn shielded_coordinator_arc(
        &self,
    ) -> Result<
        std::sync::Arc<platform_wallet::wallet::shielded::NetworkShieldedCoordinator>,
        TaskError,
    > {
        self.inner
            .pwm
            .shielded_coordinator()
            .await
            .ok_or(TaskError::ShieldedNotConfigured)
    }

    /// Bind an already available test seed under the same admission as production.
    #[cfg(test)]
    pub(crate) async fn ensure_shielded_bound(
        &self,
        seed_hash: &WalletSeedHash,
        seed: &[u8],
    ) -> Result<(), TaskError> {
        let admission = self.shielded_operation_admission().await;
        self.ensure_shielded_bound_admitted(&admission, seed_hash, seed)
            .await
    }

    /// Idempotently bind Orchard ZIP-32 keys while the caller holds shared
    /// admission across its secret session.
    pub(crate) async fn ensure_shielded_bound_admitted(
        &self,
        _admission: &tokio::sync::RwLockReadGuard<'_, ()>,
        seed_hash: &WalletSeedHash,
        seed: &[u8],
    ) -> Result<(), TaskError> {
        let wallet = self.resolve_wallet(seed_hash).await?;
        #[cfg(test)]
        let barrier = self
            .inner
            .shielded_bind_test_barrier
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        #[cfg(test)]
        if let Some(barrier) = barrier {
            barrier.wait().await;
            barrier.wait().await;
        }
        if wallet.is_shielded_bound().await {
            return Ok(());
        }
        let coordinator = self.shielded_coordinator_arc().await?;
        wallet
            .bind_shielded(seed, &[0], &coordinator)
            .await
            .map_err(|e| TaskError::WalletBackend {
                source: Arc::new(e),
            })?;
        self.discover_pending_shields(seed_hash).await
    }

    #[cfg(test)]
    pub(crate) async fn bind_shielded_from_persisted_for_test(
        &self,
        seed_hash: &WalletSeedHash,
    ) -> Result<bool, TaskError> {
        let wallet = self.resolve_wallet(seed_hash).await?;
        let coordinator = self.shielded_coordinator_arc().await?;
        wallet
            .bind_shielded_from_persisted(&[0], &coordinator)
            .await
            .map_err(|error| TaskError::WalletBackend {
                source: Arc::new(error),
            })
    }

    /// Bind Orchard keys for `seed_hash` by resolving its HD seed just-in-time
    /// through the [`SecretAccess`](super::SecretAccess) chokepoint, then delegating to
    /// [`Self::ensure_shielded_bound_admitted`].
    ///
    /// The headless sibling of the Phase-C-bind call in
    /// `bootstrap_wallet_addresses_jit`: an unprotected wallet resolves
    /// prompt-free via the no-passphrase fast-path; a protected one needs its
    /// seed already promoted to the session cache. Idempotent — exits
    /// immediately when the wallet is already bound. The Phase-G `shielded_init`
    /// MCP tool uses this so an agent can bind a wallet without a GUI prompt.
    #[cfg(any(feature = "mcp", feature = "cli"))]
    pub(crate) async fn ensure_shielded_bound_jit(
        &self,
        seed_hash: &WalletSeedHash,
    ) -> Result<(), TaskError> {
        let admission = self.shielded_operation_admission().await;
        let scope = Self::hd_scope(seed_hash);
        self.inner
            .secret_access
            .with_secret_session(&scope, async |session| {
                let plaintext = session.plaintext();
                let seed = plaintext.expose_hd_seed().ok_or(TaskError::WalletLocked)?;
                self.ensure_shielded_bound_admitted(&admission, seed_hash, seed)
                    .await
            })
            .await
    }

    /// Warm the Orchard proving key so the first shielded spend does not block.
    ///
    /// The Halo2 proving key takes ~30 s to build on first use; this primes the
    /// process-global cache ahead of time. Runs on a blocking thread so the
    /// async runtime keeps serving other work during the build, and is
    /// idempotent — a second call returns immediately. Returns whether the key
    /// is ready afterwards (a `spawn_blocking` panic leaves it unbuilt → `false`).
    /// The Phase-G `shielded_init` MCP tool calls this during headless setup.
    #[cfg(any(feature = "mcp", feature = "cli"))]
    pub(crate) async fn warm_shielded_prover(&self) -> bool {
        tokio::task::spawn_blocking(|| {
            let prover = platform_wallet::wallet::shielded::CachedOrchardProver::new();
            prover.warm_up();
            prover.is_ready()
        })
        .await
        .unwrap_or(false)
    }

    /// Fund the shielded pool from a Core asset lock through the upstream
    /// orchestrator pipeline.
    ///
    /// Mirrors `fund_platform_address` exactly: the `asset_lock_signer` is a
    /// `DetSigner` borrowed from the held JIT session, and the upstream method
    /// owns the full IS→CL fallback + `consume_asset_lock` path.  A single
    /// `(recipient, None)` entry passes the whole lock value (minus the flat
    /// shielded fee) to `recipient`.
    ///
    /// The Orchard prover is created internally via
    /// `CachedOrchardProver::new()` — callers do not supply a prover.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn shield_from_asset_lock(
        &self,
        seed_hash: &WalletSeedHash,
        funding: platform_wallet::wallet::asset_lock::AssetLockFunding,
        recipient: dash_sdk::dpp::address_funds::OrchardAddress,
        dummy_outputs: usize,
        settings: Option<dash_sdk::platform::transition::put_settings::PutSettings>,
    ) -> Result<(), TaskError> {
        let _shielded_lifecycle = self.shielded_operation_admission().await;
        let coordinator = self.shielded_coordinator_arc().await?;
        let _spend = self.begin_core_spend(seed_hash);
        self.ensure_asset_lock_within_input_cap(seed_hash, &funding)
            .await?;
        let scope = Self::hd_scope(seed_hash);
        self.inner
            .secret_access
            .with_secret_session(&scope, async |session| {
                // The wallet may have changed during the prompt.
                self.ensure_asset_lock_within_input_cap(seed_hash, &funding)
                    .await?;
                let asset_lock_signer =
                    DetSigner::from_held(session.plaintext(), self.inner.network);
                let wallet = self.resolve_wallet(seed_hash).await?;
                let prover: &'static platform_wallet::wallet::shielded::CachedOrchardProver =
                    &platform_wallet::wallet::shielded::CachedOrchardProver;
                wallet
                    .shielded_fund_from_asset_lock(
                        &coordinator,
                        funding,
                        vec![(recipient, None)],
                        &asset_lock_signer,
                        prover,
                        None,
                        dummy_outputs,
                        settings,
                        // User-facing funding: wait indefinitely for the
                        // ChainLock (the broadcast lock is pending, never failed).
                        None,
                        None,
                    )
                    .await
                    .map_err(map_shielded_op_error)
            })
            .await
    }

    /// Shield platform-address credits (Type 15) into the Orchard pool.
    ///
    /// The `signer` authorises the per-address `AddressWitness`; it is a
    /// `DetPlatformSigner` built from the held JIT seed and `path_index`.
    /// Build `path_index` via `PlatformPathIndex::from_wallet` before calling —
    /// the same pattern as `fund_platform_address`.
    ///
    /// The Orchard prover is created internally via
    /// `CachedOrchardProver::new()` — callers do not supply a prover.
    pub(crate) async fn shield_from_balance(
        &self,
        seed_hash: &WalletSeedHash,
        path_index: &PlatformPathIndex,
        shielded_account: u32,
        payment_account: u32,
        amount: u64,
    ) -> Result<(), TaskError> {
        let _shielded_lifecycle = self.shielded_operation_admission().await;
        // No shield Max is quoted while this runs. `ShieldFromBalance` holds
        // its own guard on through the sync pass that reads the spend back.
        let _shielding = self.begin_platform_shield(seed_hash);
        let coordinator = self.shielded_coordinator_arc().await?;
        // The planner's verdict, before any prompt: an amount above its
        // maximum is refused with the maximum it can shield. A failed read
        // leaves the verdict to the planner inside the build.
        let wallet = self.resolve_wallet(seed_hash).await?;
        if let Ok(preflight) = wallet.shielded_shield_preflight(payment_account).await {
            let max_shieldable = if preflight.can_shield {
                preflight.max_shieldable_credits
            } else {
                0
            };
            if amount > max_shieldable {
                // The refusal the planner itself would give for this amount.
                let source =
                    platform_wallet::error::PlatformWalletError::PlatformShieldCapacityExceeded {
                        available: preflight.usable_balance_credits,
                        required: amount.saturating_add(preflight.fee_reserve_credits),
                    };
                return Err(shield_capacity_exceeded_error(
                    source,
                    Ok(preflight),
                    amount,
                ));
            }
        }
        let scope = Self::hd_scope(seed_hash);
        self.inner
            .secret_access
            .with_secret_session(&scope, async |session| {
                let plaintext = session.plaintext();
                let seed = plaintext.expose_hd_seed().ok_or(TaskError::WalletLocked)?;
                let signer = DetPlatformSigner::from_held(seed, self.inner.network, path_index);
                let wallet = self.resolve_wallet(seed_hash).await?;
                let prover = platform_wallet::wallet::shielded::CachedOrchardProver::new();
                match wallet
                    .shielded_shield_from_account(
                        &coordinator,
                        shielded_account,
                        payment_account,
                        amount,
                        &signer,
                        &prover,
                    )
                    .await
                {
                    Ok(()) => Ok(()),
                    // The refusal's own figure includes the fee reserve; a
                    // fresh plan states the maximum the user can act on.
                    Err(
                        source @ platform_wallet::error::PlatformWalletError::PlatformShieldCapacityExceeded {
                            ..
                        },
                    ) => Err(shield_capacity_exceeded_error(
                        source,
                        wallet.shielded_shield_preflight(payment_account).await,
                        amount,
                    )),
                    Err(source) => Err(map_shielded_op_error(source)),
                }
            })
            .await
    }

    /// Shielded → shielded transfer from `account`'s notes to `recipient`.
    ///
    /// The HD seed is resolved just-in-time through the
    /// [`SecretAccess`](super::SecretAccess) chokepoint: upstream re-derives the
    /// Orchard spend keyset (ASK included) from it for this call only and drops
    /// it on return, so the spend authority is never left resident. An
    /// unprotected wallet resolves prompt-free; a protected one is prompted for
    /// its passphrase unless already cached, and a dismissed or headless prompt
    /// surfaces as [`TaskError::SecretPromptCancelled`] /
    /// [`TaskError::SecretPromptUnavailable`]. A non-HD secret at this HD scope
    /// is a structural invariant failure and returns
    /// [`TaskError::WalletStateInconsistent`] — see
    /// `hd_seed_for_shielded_spend`.
    ///
    /// The Orchard prover is created internally via
    /// `CachedOrchardProver::new()` — callers do not supply a prover.
    pub(crate) async fn shielded_transfer(
        &self,
        seed_hash: &WalletSeedHash,
        account: u32,
        recipient_raw_43: &[u8; 43],
        amount: u64,
        memo: [u8; 36],
    ) -> Result<(), TaskError> {
        let _shielded_lifecycle = self.shielded_operation_admission().await;
        // coordinator / wallet / prover need no seed, so resolve them before the
        // secret session to trim its front edge and fail fast (ShieldedNotConfigured
        // / WalletNotLoaded) without prompting for a passphrase.
        let coordinator = self.shielded_coordinator_arc().await?;
        let wallet = self.resolve_wallet(seed_hash).await?;
        let prover = platform_wallet::wallet::shielded::CachedOrchardProver::new();
        let scope = Self::hd_scope(seed_hash);
        self.inner
            .secret_access
            .with_secret_session(&scope, async |session| {
                let plaintext = session.plaintext();
                let seed = hd_seed_for_shielded_spend(&plaintext)?;
                wallet
                    .shielded_transfer_to(
                        &coordinator,
                        seed,
                        account,
                        recipient_raw_43,
                        amount,
                        memo,
                        &prover,
                    )
                    .await
                    .map_err(map_shielded_op_error)
            })
            .await
    }

    /// Unshield from `account`'s notes to a transparent platform address
    /// (bech32m `"dash1…"` / `"tdash1…"` string).
    ///
    /// The HD seed is resolved just-in-time through the
    /// [`SecretAccess`](super::SecretAccess) chokepoint (see
    /// [`shielded_transfer`](Self::shielded_transfer) for the spend-authority
    /// lifetime and the prompt / failure-mode behaviour).
    ///
    /// The Orchard prover is created internally via
    /// `CachedOrchardProver::new()` — callers do not supply a prover.
    pub(crate) async fn shielded_unshield(
        &self,
        seed_hash: &WalletSeedHash,
        account: u32,
        to_platform_addr_bech32m: &str,
        amount: u64,
    ) -> Result<(), TaskError> {
        let _shielded_lifecycle = self.shielded_operation_admission().await;
        let coordinator = self.shielded_coordinator_arc().await?;
        let wallet = self.resolve_wallet(seed_hash).await?;
        let prover = platform_wallet::wallet::shielded::CachedOrchardProver::new();
        let scope = Self::hd_scope(seed_hash);
        self.inner
            .secret_access
            .with_secret_session(&scope, async |session| {
                let plaintext = session.plaintext();
                let seed = hd_seed_for_shielded_spend(&plaintext)?;
                wallet
                    .shielded_unshield_to(
                        &coordinator,
                        seed,
                        account,
                        to_platform_addr_bech32m,
                        amount,
                        &prover,
                    )
                    .await
                    .map_err(map_shielded_op_error)
            })
            .await
    }

    /// Withdraw from `account`'s notes to a Core L1 address (Base58Check).
    ///
    /// The HD seed is resolved just-in-time through the
    /// [`SecretAccess`](super::SecretAccess) chokepoint (see
    /// [`shielded_transfer`](Self::shielded_transfer) for the spend-authority
    /// lifetime and the prompt / failure-mode behaviour).
    ///
    /// The Orchard prover is created internally via
    /// `CachedOrchardProver::new()` — callers do not supply a prover.
    pub(crate) async fn shielded_withdraw(
        &self,
        seed_hash: &WalletSeedHash,
        account: u32,
        to_core_address: &str,
        amount: u64,
        core_fee_per_byte: u32,
    ) -> Result<(), TaskError> {
        let _shielded_lifecycle = self.shielded_operation_admission().await;
        let coordinator = self.shielded_coordinator_arc().await?;
        let wallet = self.resolve_wallet(seed_hash).await?;
        let prover = platform_wallet::wallet::shielded::CachedOrchardProver::new();
        let scope = Self::hd_scope(seed_hash);
        self.inner
            .secret_access
            .with_secret_session(&scope, async |session| {
                let plaintext = session.plaintext();
                let seed = hd_seed_for_shielded_spend(&plaintext)?;
                wallet
                    .shielded_withdraw_to(
                        &coordinator,
                        seed,
                        account,
                        to_core_address,
                        amount,
                        core_fee_per_byte,
                        &prover,
                    )
                    .await
                    .map_err(map_shielded_op_error)
            })
            .await
    }

    /// Per-account unspent shielded balance for `seed_hash`'s wallet.
    ///
    /// Returns an empty map when the wallet is not bound or has no shielded
    /// balance.  This is the push-snapshot producer (Phase E): the result is
    /// written into `AppContext::shielded_balances` by `on_shielded_sync_completed`.
    pub(crate) async fn shielded_balances(
        &self,
        seed_hash: &WalletSeedHash,
    ) -> Result<std::collections::BTreeMap<u32, u64>, TaskError> {
        let coordinator = self.shielded_coordinator_arc().await?;
        let wallet = self.resolve_wallet(seed_hash).await?;
        wallet
            .shielded_balances(&coordinator)
            .await
            .map_err(|e| TaskError::WalletBackend {
                source: Arc::new(e),
            })
    }

    /// The default Orchard payment address for `account` on `seed_hash`'s wallet
    /// (raw 43-byte representation).  Returns `None` if the wallet is not bound
    /// or `account` is not registered.
    pub async fn shielded_default_address(
        &self,
        seed_hash: &WalletSeedHash,
        account: u32,
    ) -> Result<Option<[u8; 43]>, TaskError> {
        let wallet = self.resolve_wallet(seed_hash).await?;
        Ok(wallet.shielded_default_address(account).await)
    }

    /// Force an immediate shielded sync pass (network-wide across every bound
    /// wallet on the coordinator).
    ///
    /// `sync_now` fires `on_shielded_sync_completed` synchronously before it
    /// returns, so the [`EventBridge`](super::EventBridge) has already written the post-sync
    /// per-wallet balances into `AppContext::shielded_balances` (Phase E) by the
    /// time this resolves — a subsequent `shielded_balance_credits` read sees
    /// the fresh figure. The 60-second background loop is the normal driver;
    /// this is the explicit-refresh primitive for the backend-e2e lifecycle test
    /// and the Phase-G `shielded_sync` MCP tool. A no-op when shielded support
    /// was never configured (empty coordinator → empty pass).
    pub async fn sync_shielded_now(&self, force: bool) {
        self.inner.pwm.shielded_sync_arc().sync_now(force).await;
    }

    /// Run a Platform-address sync pass after an operation spent
    /// Platform-address credits, waiting up to `wait` for it.
    ///
    /// Upstream's shield drops the proven post-state of its input addresses,
    /// so until a pass runs, both the shield planner and DET's per-address
    /// balances still hold the spent credits, and a shield Max quoted from
    /// them is refused. The pass refreshes upstream's balances and fires the
    /// push that rewrites DET's, which moves the send form's quote key.
    ///
    /// Best-effort: the pass runs on its own thread, so an expired wait ends
    /// only the wait, and nothing here can fail the spend. While another pass
    /// is in flight this one is skipped; the background loop's next pass
    /// catches up.
    pub(crate) async fn sync_platform_addresses_after_spend(&self, wait: std::time::Duration) {
        let coordinator = self.inner.pwm.platform_address_sync_arc();
        // rustc cannot prove the pass's future `Send` (rust#100013), so it
        // runs the way upstream's own loop runs it: `block_on` on a thread
        // of its own.
        let runtime = tokio::runtime::Handle::current();
        let pass = tokio::task::spawn_blocking(move || runtime.block_on(coordinator.sync_now()));
        await_post_spend_sync(pass, wait).await;
    }
}

/// Wait up to `wait` for a post-spend sync pass; its outcome is only logged.
async fn await_post_spend_sync<T>(pass: tokio::task::JoinHandle<T>, wait: std::time::Duration) {
    match tokio::time::timeout(wait, pass).await {
        Ok(Ok(_summary)) => {}
        Ok(Err(error)) => {
            let error = BackendTaskJoinError::from(error);
            tracing::warn!(?error, "Platform-address sync after a spend did not finish");
        }
        Err(_elapsed) => {
            tracing::debug!("Platform-address sync after a spend is still running");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use zeroize::Zeroizing;

    /// A post-spend sync pass that panicked is logged without its panic text.
    #[tokio::test]
    async fn panicked_post_spend_sync_is_logged_without_its_panic_message() {
        let panic_text = "synthetic-seed-words-for-a-sync-pass";
        let log = crate::test_support::CapturedLog::start();
        let pass = tokio::task::spawn_blocking(move || {
            panic!("{panic_text}");
        });

        await_post_spend_sync(pass, std::time::Duration::from_secs(30)).await;
        let text = log.text();
        assert!(!text.contains(panic_text), "{text}");
        assert!(text.contains("panicked: true"), "{text}");
    }

    /// An HD-seed secret resolves to its 64 raw bytes — the common shielded-spend
    /// path.
    #[test]
    fn hd_seed_for_shielded_spend_accepts_hd_seed() {
        let seed = Zeroizing::new(crate::test_support::keys::seed());
        let plaintext = SecretPlaintext::HdSeed(&seed);
        let got = hd_seed_for_shielded_spend(&plaintext).expect("an HD seed must resolve");
        assert_eq!(got, &*seed);
    }

    /// A non-HD-seed secret at an HD scope is a structural wallet inconsistency,
    /// distinct from the protected-wallet prompt path.
    #[test]
    fn hd_seed_for_shielded_spend_rejects_non_hd_secret_as_wallet_state_inconsistent() {
        let key = Zeroizing::new(crate::test_support::keys::secret_bytes());
        let plaintext = SecretPlaintext::SingleKey(&key);
        let err = hd_seed_for_shielded_spend(&plaintext)
            .expect_err("a non-HD-seed secret must not yield a shielded spend key");
        assert!(
            matches!(err, TaskError::WalletStateInconsistent),
            "got {err:?}"
        );
    }
}

#[cfg(test)]
mod pending_shield_tests {
    use super::*;
    #[tokio::test]
    async fn pending_shield_wallet_removal_clears_only_its_entries() {
        let dir = tempfile::tempdir().unwrap();
        let app = crate::context::test_support::wired_test_app_context(dir.path()).await;
        let backend = app.wallet_backend().unwrap();
        for seed in [[1; 32], [2; 32]] {
            for vout in 0..2 {
                let mut out_point = dash_sdk::dpp::dashcore::OutPoint::null();
                out_point.vout = vout;
                backend.inner.pending_shields.lock().unwrap().insert(
                    (seed, out_point),
                    crate::model::pending_shield::PendingShield {
                        out_point,
                        amount_duffs: 100_000_000,
                        recipient: [0; 43],
                    },
                );
            }
        }
        backend.forget_wallet_local_state(&[1; 32], None).unwrap();
        let remaining = backend.pending_shields();
        assert_eq!(remaining.len(), 2);
        assert!(remaining.iter().all(|(seed, _)| *seed == [2; 32]));
    }

    #[test]
    fn pending_shield_duplicate_claim_does_not_release_running_claim() {
        let runs = std::sync::Mutex::new(std::collections::BTreeSet::new());
        let key = ([0; 32], dash_sdk::dpp::dashcore::OutPoint::null());
        let first = PendingShieldClaim::new(&runs, key).unwrap();
        assert!(PendingShieldClaim::new(&runs, key).is_none());
        assert!(PendingShieldClaim::new(&runs, key).is_none());
        drop(first);
        assert!(PendingShieldClaim::new(&runs, key).is_some());
    }
}
