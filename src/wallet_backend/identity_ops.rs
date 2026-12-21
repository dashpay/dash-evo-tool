//! Identity registration / top-up and platform-address funding on
//! [`WalletBackend`].
//!
//! These methods own the seed-bearing identity lifecycle: they open a
//! just-in-time [`SecretAccess`](super::SecretAccess) session, provision the
//! identity-funding accounts the watch-only live wallet lacks, and drive the
//! upstream orchestrated register / top-up / asset-lock funding pipelines.
//! Upstream errors are classified into typed `TaskError` variants by the
//! `map_identity_*` / `map_platform_address_fund_error` helpers.

use crate::backend_task::error::{
    TaskError, unresolved_top_up_funding, unresolved_top_up_funding_in,
};
use crate::model::fee_estimation::identity_topup_min_funding_duffs;
use crate::model::identity_balance::BalanceProvenance;
use crate::model::wallet::WalletSeedHash;
use dash_sdk::dpp::key_wallet::ChildIndex;
use std::sync::Arc;

use super::{
    DetPlatformSigner, DetSigner, PlatformPathIndex, WalletBackend, WalletId, funding_saved_or,
    map_external_top_up_error, map_identity_register_error, map_identity_top_up_error,
    map_platform_address_fund_error,
};

use dash_sdk::dpp::key_wallet::account::Account;
use dash_sdk::dpp::key_wallet::bip32::ExtendedPubKey;
use platform_wallet::changeset::{
    AccountRegistrationEntry, PersistenceError, PlatformWalletChangeSet, PlatformWalletPersistence,
};

/// Total attempts for a transient persister failure on the funding-account
/// path. Mirrors upstream's `PERSIST_RETRY_MAX_ATTEMPTS` on the
/// wallet-registration path, which is `pub(super)` there and so unreachable
/// from DET.
const PERSIST_RETRY_MAX_ATTEMPTS: u32 = 4;

/// Backoff before the first retry; doubles up to [`PERSIST_RETRY_MAX_BACKOFF`].
const PERSIST_RETRY_INITIAL_BACKOFF: std::time::Duration = std::time::Duration::from_millis(20);

/// Ceiling for the doubling backoff, so a busy database still surfaces
/// promptly (worst case with the constants above: 20 + 40 + 80 ≈ 140 ms).
const PERSIST_RETRY_MAX_BACKOFF: std::time::Duration = std::time::Duration::from_millis(200);

/// The all-zero `WalletId` upstream storage reserves as the spelling of
/// "owned by no wallet": every scope-aware reader and writer maps it to a
/// NULL `wallet_id`. Never a real wallet id.
const UNOWNED_WALLET_SCOPE: WalletId = [0u8; 32];

/// The two identity-funding account flavours DET provisions. Parsing the
/// caller's intent into this once (at [`WalletBackend::ensure_identity_funding_accounts`])
/// removes the repeated `AccountType` matches — and their `unreachable!` arms —
/// inside [`WalletBackend::provision_identity_funding_account`], and makes the
/// unsupported-account-type case unrepresentable.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Funding {
    /// The identity-registration funding account.
    Registration,
    /// The per-identity top-up funding account at the given registration index.
    TopUp(ChildIndex),
    /// The single top-up funding account bound to no identity index — what a
    /// top-up of an identity this wallet does not own draws its credit output
    /// from, since no index in this wallet's tree describes that identity.
    TopUpNotBound,
}

impl Funding {
    /// The upstream account type this funding flavour derives and registers.
    fn account_type(self) -> dash_sdk::dpp::key_wallet::AccountType {
        use dash_sdk::dpp::key_wallet::AccountType;
        match self {
            Self::Registration => AccountType::IdentityRegistration,
            Self::TopUp(registration_index) => AccountType::IdentityTopUp { registration_index },
            Self::TopUpNotBound => AccountType::IdentityTopUpNotBoundToIdentity,
        }
    }

    /// Whether the managed (info-side) collection holds this funding account.
    fn is_managed(
        self,
        info: &platform_wallet::wallet::platform_wallet::PlatformWalletInfo,
    ) -> bool {
        match self {
            Self::Registration => info.core_wallet.accounts.identity_registration.is_some(),
            Self::TopUp(registration_index) => info
                .core_wallet
                .accounts
                .identity_topup
                .contains_key(&registration_index),
            Self::TopUpNotBound => info.core_wallet.accounts.identity_topup_not_bound.is_some(),
        }
    }

    /// This funding account as the key-wallet holds it, if at all.
    fn account(self, kw: &dash_sdk::dpp::key_wallet::wallet::Wallet) -> Option<&Account> {
        match self {
            Self::Registration => kw.accounts.identity_registration.as_ref(),
            Self::TopUp(registration_index) => kw.accounts.identity_topup.get(&registration_index),
            Self::TopUpNotBound => kw.accounts.identity_topup_not_bound.as_ref(),
        }
    }

    /// Drop this funding account from both in-memory collections, so the next
    /// provisioning attempt re-creates and re-persists it instead of
    /// short-circuiting on the presence guards.
    fn remove(
        self,
        kw: &mut dash_sdk::dpp::key_wallet::wallet::Wallet,
        info: &mut platform_wallet::wallet::platform_wallet::PlatformWalletInfo,
    ) {
        match self {
            Self::Registration => {
                kw.accounts.identity_registration = None;
                info.core_wallet.accounts.identity_registration = None;
            }
            Self::TopUp(registration_index) => {
                kw.accounts.identity_topup.remove(&registration_index);
                info.core_wallet
                    .accounts
                    .identity_topup
                    .remove(&registration_index);
            }
            Self::TopUpNotBound => {
                kw.accounts.identity_topup_not_bound = None;
                info.core_wallet.accounts.identity_topup_not_bound = None;
            }
        }
    }
}

/// One provisioned identity-funding account as the wallet holds it, for
/// asserting that a restart restored the same account rather than a
/// same-shaped placeholder.
#[cfg(test)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FundingAccountView {
    /// Account type on the key-wallet account — carries the registration index
    /// for [`AccountType::IdentityTopUp`](dash_sdk::dpp::key_wallet::AccountType::IdentityTopUp).
    pub account_type: dash_sdk::dpp::key_wallet::AccountType,
    /// The account xpub funding-address derivation reads.
    pub account_xpub: dash_sdk::dpp::key_wallet::bip32::ExtendedPubKey,
    /// Whether the managed (info-side) collection also holds the account.
    pub managed: bool,
}

/// Per-wallet serialisation for identity-funding provisioning.
///
/// A provisioning call reads the wallet's pending-registration set, releases
/// the manager guard for the persist, then writes the set back. Overlapping
/// calls interleave those read-modify-write cycles and one call's bookkeeping
/// lands on top of the other's — leaving a registration that never reached the
/// manifest with nothing recorded to rewrite it. The manager guard used to
/// serialise these by accident; it is deliberately released for the persist
/// now (holding a process-wide lock across a retry backoff stalls every
/// wallet), so this carries the invariant explicitly, and per wallet.
///
/// Lock order is provisioning lock → manager guard, never the reverse.
#[derive(Default)]
pub(super) struct FundingProvisionLocks {
    locks: std::sync::Mutex<
        std::collections::BTreeMap<WalletId, std::sync::Weak<tokio::sync::Mutex<()>>>,
    >,
}

impl FundingProvisionLocks {
    async fn lock(&self, wallet_id: WalletId) -> tokio::sync::OwnedMutexGuard<()> {
        let wallet_lock = {
            let mut locks = self
                .locks
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            locks.retain(|_, lock| lock.strong_count() > 0);
            match locks.get(&wallet_id).and_then(std::sync::Weak::upgrade) {
                Some(lock) => lock,
                None => {
                    let lock = Arc::new(tokio::sync::Mutex::new(()));
                    locks.insert(wallet_id, Arc::downgrade(&lock));
                    lock
                }
            }
        };
        wallet_lock.lock_owned().await
    }
}

/// Whether a failed registration write permits removing the account from memory.
enum RegistrationPersistFailure {
    /// A transient attempt exposed the registration to the shared buffer.
    /// It may already be durable; retain the account and its pending rewrite.
    Staged(PersistenceError),
    /// The first attempt failed terminally, without an earlier buffered write.
    Discarded(PersistenceError),
}

impl RegistrationPersistFailure {
    fn into_task_error(self) -> TaskError {
        let (Self::Staged(source) | Self::Discarded(source)) = self;
        let source = Box::new(source);
        if source.is_transient() {
            TaskError::IdentityFundingAccountPersistBusy { source }
        } else {
            TaskError::IdentityFundingAccountPersistFailed { source }
        }
    }
}

/// Retry `op` while it fails transiently, with bounded exponential backoff,
/// and classify whatever error survives.
///
/// Mirrors upstream's `retry_transient` on the wallet-registration path. The
/// sleep is async so it yields the Tokio worker rather than spinning.
async fn retry_transient<F>(mut op: F) -> Result<(), RegistrationPersistFailure>
where
    F: FnMut() -> Result<(), PersistenceError>,
{
    let mut backoff = PERSIST_RETRY_INITIAL_BACKOFF;
    let mut attempt: u32 = 1;
    loop {
        match op() {
            Ok(()) => return Ok(()),
            Err(e) if !e.is_transient() && attempt == 1 => {
                return Err(RegistrationPersistFailure::Discarded(e));
            }
            // A previous transient attempt may have been committed by another writer.
            Err(e) if !e.is_transient() || attempt >= PERSIST_RETRY_MAX_ATTEMPTS => {
                return Err(RegistrationPersistFailure::Staged(e));
            }
            Err(e) => {
                tracing::debug!(
                    attempt,
                    max_attempts = PERSIST_RETRY_MAX_ATTEMPTS,
                    backoff_ms = backoff.as_millis() as u64,
                    error = %e,
                    "identity-funding account registration hit a transient persister failure; backing off before rewriting the registration"
                );
                tokio::time::sleep(backoff).await;
                backoff = backoff.saturating_mul(2).min(PERSIST_RETRY_MAX_BACKOFF);
                attempt += 1;
            }
        }
    }
}

/// Write these account registrations through `persister`, so a cold boot
/// rebuilds the accounts from the manifest.
///
/// A `store` the backend answers
/// [`store_commits_inline`](PlatformWalletPersistence::store_commits_inline)
/// for is the whole write, and no `flush` follows it. Such a `store` has
/// already committed its transaction, so the follow-up could add no
/// durability, only exposure: the buffer is shared per wallet, so that call
/// would adopt whatever another writer had parked in it and hand us that
/// stranger's failure — classifying a registration whose row is already on
/// disk as discarded, and evicting its account from memory. DET's SQLite
/// persister answers `true` (it runs in `FlushMode::Immediate`), which is
/// asked here rather than assumed, so selecting another flush mode at the
/// construction site changes the write shape instead of silently costing the
/// durability this function reports.
///
/// A backend that only buffers is flushed in the same attempt: there, nothing
/// is durable until the flush, and a failure at either step is one failure of
/// one attempt — retried and classified together.
///
/// Every attempt — the first and each retry — **resupplies** the entries
/// rather than issuing a bare `flush`, which answers `Ok(())` on an empty
/// buffer and so cannot distinguish "committed" from "thrown away by somebody
/// else". Resupplying is safe precisely here, and the general "re-`store`
/// would double-merge" caution does not bind: `account_registrations` merges
/// by `extend` and applies through `UPSERT_ACCOUNT_SQL`, an
/// `ON CONFLICT(wallet_id, account_type, account_index, …) DO UPDATE` keyed on
/// the account's identity, so writing the same entry twice is idempotent.
async fn persist_account_registrations(
    persister: &dyn PlatformWalletPersistence,
    wallet_id: WalletId,
    entries: &[AccountRegistrationEntry],
) -> Result<(), RegistrationPersistFailure> {
    retry_transient(|| {
        let changeset = PlatformWalletChangeSet {
            account_registrations: entries.to_vec(),
            ..Default::default()
        };
        persister.store(wallet_id, changeset)?;
        if persister.store_commits_inline() {
            return Ok(());
        }
        persister.flush(wallet_id)
    })
    .await
}

/// `stored` with `fetched`, answered at `metadata`, folded in by upstream's
/// `ManagedIdentity::take_fetched_identity`: raised key limits are kept, and
/// below the stored revision so are the stored keys and any permanent
/// disable. The balance is the fetched one; the caller orders it.
///
/// TODO(platform-wallet): a fetch at the stored revision still takes
/// reversible key states whole, so a lagging proof can undo one
/// (dashpay/platform#5542 item 6).
pub(crate) fn fold_fetched_identity(
    stored: &dash_sdk::platform::Identity,
    fetched: &dash_sdk::platform::Identity,
    metadata: &dash_sdk::dapi_grpc::platform::v0::ResponseMetadata,
) -> dash_sdk::platform::Identity {
    let mut managed = platform_wallet::ManagedIdentity::new_out_of_wallet(stored.clone());
    managed.take_fetched_identity(
        fetched,
        platform_wallet::BlockTime::new(
            metadata.height,
            metadata.core_chain_locked_height,
            metadata.time_ms,
        ),
    );
    managed.identity
}

impl WalletBackend {
    /// Register a new identity on Platform funded by an asset lock built and
    /// tracked-to-finality by the upstream `AssetLockManager`. Returns the
    /// persisted [`Identity`](dash_sdk::platform::Identity).
    ///
    /// Wraps upstream `IdentityWallet::register_identity_with_funding` —
    /// upstream handles asset-lock build/broadcast, IS→CL fallback with the
    /// CL-height-too-low retry, the actual `PutIdentity` submission, and the
    /// asset-lock cleanup. The DET retry loop around `UnknownVersionError`
    /// and the manual IS-proof-invalid fallback are no longer needed at the
    /// caller — upstream owns both paths.
    ///
    /// `funding` is the upstream funding selector — `FromWalletBalance`
    /// builds a fresh asset lock, `FromExistingAssetLock` resumes from a
    /// tracked outpoint (the wallet-backend tracker is the single source of
    /// asset-lock state).
    pub async fn register_identity(
        &self,
        seed_hash: &WalletSeedHash,
        identity_index: u32,
        funding: platform_wallet::wallet::asset_lock::AssetLockFunding,
        keys_map: std::collections::BTreeMap<u32, dash_sdk::dpp::identity::IdentityPublicKey>,
        identity_signer: &crate::model::qualified_identity::QualifiedIdentity,
        settings: Option<dash_sdk::platform::transition::put_settings::PutSettings>,
    ) -> Result<dash_sdk::platform::Identity, TaskError> {
        let _spend = self.begin_core_spend(seed_hash);
        self.ensure_asset_lock_within_input_cap(seed_hash, &funding)
            .await?;
        let scope = Self::hd_scope(seed_hash);
        self.inner
            .secret_access
            .with_secret_session(&scope, async |session| {
                // Re-provisioning idempotent. Run inside the session so the
                // seed is available for hardened xpub derivation (the live
                // wallet is watch-only).
                let plaintext = session.plaintext();
                let seed = plaintext
                    .expose_hd_seed()
                    .ok_or(TaskError::WalletStateInconsistent)?;
                self.ensure_identity_funding_accounts(seed_hash, seed, identity_index)
                    .await?;
                // The wallet may have changed during the prompt.
                self.ensure_asset_lock_within_input_cap(seed_hash, &funding)
                    .await?;
                let asset_lock_signer =
                    DetSigner::from_held(session.plaintext(), self.inner.network);
                let wallet = self.resolve_wallet(seed_hash).await?;
                wallet
                    .identity()
                    .register_identity_with_funding(
                        funding,
                        identity_index,
                        keys_map,
                        identity_signer,
                        &asset_lock_signer,
                        // DET registers secp256k1 keys only; each takes its
                        // derivation breadcrumb by type, so no seed is needed.
                        None,
                        settings,
                    )
                    .await
                    .map_err(map_identity_register_error)
            })
            .await
    }

    /// Ensure `identity` (wallet-owned at HD `identity_index`) is registered in
    /// the upstream `IdentityManager` for `seed_hash`, so identity ops that look
    /// the identity up there (currently: top-up) can find it.
    ///
    /// **Precondition: `seed_hash` owns `identity`** — its DET wallet link names
    /// this wallet. Registering another wallet's identity here files that
    /// identity's keys under this wallet, which its next load cannot resolve.
    ///
    /// Idempotent: a no-op once the identity is managed, and a concurrent
    /// `IdentityAlreadyExists` is treated as success. Touches only public-key
    /// data — never the seed — so it is safe to call while the wallet is LOCKED.
    ///
    /// Returns `true` when this call newly registered the identity, `false` when
    /// it was already managed — so the reconcile driver logs only real changes.
    ///
    /// # Errors
    /// [`TaskError::WalletNotLoaded`] if the wallet is not yet upstream
    /// registered; [`TaskError::WalletStateInconsistent`] if the resolved wallet
    /// has no manager entry; [`TaskError::IdentityWalletIndexHeld`] if the
    /// wallet holds another identity at `identity_index`;
    /// [`TaskError::WalletBackend`] on an upstream add
    /// failure other than the swallowed `IdentityAlreadyExists`.
    pub(crate) async fn ensure_identity_managed(
        &self,
        seed_hash: &WalletSeedHash,
        identity: &dash_sdk::platform::Identity,
        identity_index: u32,
    ) -> Result<bool, TaskError> {
        use dash_sdk::dpp::identity::accessors::IdentityGettersV0;
        let id = identity.id();
        let wallet = self.resolve_wallet(seed_hash).await?;
        let wallet_id = wallet.wallet_id();

        // Read-lock fast path: once the identity is managed (steady state, and
        // after the first reconcile persists it), skip the write lock entirely.
        {
            let wm = wallet.wallet_manager().read().await;
            if wm
                .get_wallet_info(&wallet_id)
                .is_some_and(|info| info.identity_manager.identity(&id).is_some())
            {
                return Ok(false);
            }
        }

        let persister = wallet.persister().clone();
        let mut wm = wallet.wallet_manager().write().await;
        let info = wm
            .get_wallet_info_mut(&wallet_id)
            .ok_or(TaskError::WalletStateInconsistent)?;
        // Re-check under the write lock — another task may have raced us in.
        if info.identity_manager.identity(&id).is_some() {
            return Ok(false);
        }
        // Upstream refuses a second identity at a held index with an untyped
        // error; check it here to report it structurally.
        if info
            .identity_manager
            .identity_id_at_index(&wallet_id, identity_index)
            .is_some()
        {
            return Err(TaskError::IdentityWalletIndexHeld {
                identity_id: id,
                identity_index,
            });
        }
        match info.identity_manager.add_identity(
            identity.clone(),
            identity_index,
            wallet_id,
            &persister,
        ) {
            Ok(()) => Ok(true),
            Err(platform_wallet::error::PlatformWalletError::IdentityAlreadyExists(_)) => Ok(false),
            Err(e) => Err(TaskError::WalletBackend {
                source: Arc::new(e),
            }),
        }
    }

    /// The ids of every identity in the upstream store that belongs to no
    /// wallet — DET's wallet-less identities. Masternode/evonode nodes are
    /// the expected case, but any identity
    /// [`AppContext::insert_local_qualified_identity`](crate::context::AppContext::insert_local_qualified_identity)
    /// stores without a wallet association lands here too.
    ///
    /// `AppContext::reconcile_unowned_identities` diffs this set against its
    /// own cheap sidecar id scan on both sides — registering what's missing
    /// here and withdrawing what's missing there — so this is also the read
    /// half of that reconcile's two-way contract, not only a test accessor.
    ///
    /// Ids are all the caller gets, but not all this costs: upstream exposes
    /// no id-only door (`SqlitePersister::load_unowned_identities` is the only
    /// public read of the unowned scope), so every row is decoded into a full
    /// `ManagedIdentity` — keys and contacts merged in — and then dropped.
    /// Acceptable because the unowned scope holds one row per wallet-less
    /// identity, i.e. this device's masternode/evonode nodes.
    pub(crate) fn unowned_identity_ids(
        &self,
    ) -> Result<std::collections::BTreeSet<dash_sdk::platform::Identifier>, TaskError> {
        Ok(self.load_unowned_identities()?.into_keys().collect())
    }

    /// Register `identity` in the upstream store as **unowned** — belonging to
    /// no wallet — so a wallet-less identity DET knows about (masternode and
    /// evonode nodes are the expected case, though any wallet-less identity
    /// takes this path) is visible to upstream instead of living only in
    /// DET's k/v sidecar. Idempotent: a no-op once the id is present in the
    /// unowned scope, whether this call or an earlier boot's reconcile put it
    /// there.
    ///
    /// The wallet scope is deliberately *no wallet*: the row is written through
    /// a persister scoped to the all-zero sentinel, which stores a NULL
    /// `identities.wallet_id`. That is what keeps the node's DET record safe —
    /// a real wallet's scope would put the row under that wallet's `ON DELETE
    /// CASCADE`, and the storage layer's `cascade_meta_on_identity_delete`
    /// trigger would then delete the node's `meta_identity` rows, i.e. DET's own
    /// `det:identity:v1` record, when that unrelated wallet is removed.
    ///
    /// **What the mirrored row does *not* carry: `identity`'s public keys.**
    /// Upstream's out-of-wallet write path persists only an identity/balance/
    /// revision changeset — it never emits a keys changeset — so a
    /// `ManagedIdentity` read back for one of these ids has a permanently
    /// *empty* key map and a `status` frozen at `Unknown`, regardless of what
    /// DET's own sidecar record holds. Tracked upstream:
    /// <https://github.com/dashpay/platform/issues/4443>. The row is also
    /// write-once: a no-op on an already-registered id means its
    /// balance/revision stay frozen at whatever they were on first
    /// registration — there is no update path today.
    ///
    /// Currently latent, not a live bug: every production reader —
    /// `AppContext::reconcile_unowned_identities` via [`Self::unowned_identity_ids`],
    /// and this method's own `bool` return — only ever consults an id, never a
    /// mirrored row's keys, status, or balance. It becomes a live bug the day
    /// a caller trusts the mirror for anything beyond presence.
    ///
    /// Returns `true` when this call newly registered the identity, `false`
    /// when it was already in the unowned scope — matching
    /// [`Self::ensure_identity_managed`], so a reconcile driver can log only
    /// real changes instead of every attempt. A `true` is a *verified* one:
    /// the row is read back before it is claimed (see Errors).
    ///
    /// # Errors
    /// [`TaskError::UnownedIdentityMirrorMissing`] when the row is absent from
    /// the unowned scope right after being written there. The readback is the
    /// only evidence available: the upsert's
    /// `WHERE identities.wallet_id IS NULL OR identities.wallet_id IS excluded.wallet_id`
    /// skips a row already filed under a wallet and reports no error for the
    /// skip, upstream offers no re-scoping write, and `add_out_of_wallet_identity`
    /// swallows a persist failure into `tracing::error!` before returning
    /// `Ok(())` (`manager/lifecycle.rs` at pin `4784de03`). A refused mirror and
    /// a failed write therefore arrive here identically — the error deliberately
    /// claims neither cause. Paid on a registration only: the already-registered
    /// fast path above returns before it.
    ///
    /// [`TaskError::WalletStorage`] if reading the unowned set fails;
    /// [`TaskError::WalletBackend`] on an upstream add failure — currently
    /// unreachable in practice, since upstream's `add_out_of_wallet_identity`
    /// returns `Ok` unconditionally, but that is an implementation detail of
    /// the pinned rev, not a documented contract.
    pub(crate) fn ensure_identity_unowned(
        &self,
        identity: &dash_sdk::platform::Identity,
    ) -> Result<bool, TaskError> {
        use dash_sdk::dpp::identity::accessors::IdentityGettersV0;
        let mut manager = self.unowned_identity_manager()?;
        if manager.identity(&identity.id()).is_some() {
            return Ok(false);
        }
        #[cfg(test)]
        let write_swallowed = self
            .inner
            .swallow_next_unowned_write
            .swap(false, std::sync::atomic::Ordering::Relaxed);
        #[cfg(not(test))]
        let write_swallowed = false;
        if !write_swallowed {
            manager
                .add_out_of_wallet_identity(identity.clone(), &self.unowned_scope_persister())
                .map_err(|e| TaskError::WalletBackend {
                    source: Arc::new(e),
                })?;
        }
        if !self.load_unowned_identities()?.contains_key(&identity.id()) {
            return Err(TaskError::UnownedIdentityMirrorMissing {
                identity_id: identity.id(),
            });
        }
        Ok(true)
    }

    /// Withdraw an identity from the upstream store's unowned scope, mirroring
    /// its removal from DET. A no-op for an identity that is not registered
    /// there — including every wallet-owned one.
    ///
    /// Upstream deletes the parent and its identity-scoped metadata. Callers
    /// must preserve this row while a listed DET identity still depends on it.
    ///
    /// Retried like registration is: the caller
    /// ([`AppContext::delete_local_qualified_identity`](crate::context::AppContext::delete_local_qualified_identity))
    /// only logs a failure, but the boot reconcile
    /// (`AppContext::reconcile_unowned_identities`) works both directions and
    /// re-issues this call for every registration whose sidecar record is
    /// gone. A removal lost to a crash or storage error between the sidecar
    /// delete and this call therefore costs one boot, not the record.
    ///
    /// An `Ok` is a *verified* one: the row is read back as gone before the
    /// removal is claimed (see Errors).
    ///
    /// # Errors
    /// [`TaskError::UnownedIdentityMirrorRemains`] when the row is still in
    /// the unowned scope right after being withdrawn from it. Upstream's
    /// `remove_identity` persists the deletion through `persist_removal`,
    /// which swallows a persister failure into `tracing::error!` and returns
    /// `()`, so the removal reports success either way (`manager/lifecycle.rs`
    /// at pin `4784de03`) — the readback is the only evidence available. Paid
    /// on a real withdrawal only: the not-registered fast path above returns
    /// before it.
    ///
    /// [`TaskError::WalletStorage`] if reading the unowned set fails;
    /// [`TaskError::WalletBackend`] on an upstream removal failure.
    pub(crate) fn remove_unowned_identity(
        &self,
        identity_id: &dash_sdk::platform::Identifier,
    ) -> Result<(), TaskError> {
        let mut manager = self.unowned_identity_manager()?;
        if manager.identity(identity_id).is_none() {
            return Ok(());
        }
        #[cfg(test)]
        let removal_swallowed = self
            .inner
            .swallow_next_unowned_removal
            .swap(false, std::sync::atomic::Ordering::Relaxed);
        #[cfg(not(test))]
        let removal_swallowed = false;
        if !removal_swallowed {
            manager
                .remove_identity(identity_id, &self.unowned_scope_persister())
                .map(|_| ())
                .map_err(|e| TaskError::WalletBackend {
                    source: Arc::new(e),
                })?;
        }
        if self.load_unowned_identities()?.contains_key(identity_id) {
            return Err(TaskError::UnownedIdentityMirrorRemains {
                identity_id: *identity_id,
            });
        }
        Ok(())
    }

    fn load_unowned_identities(
        &self,
    ) -> Result<
        std::collections::BTreeMap<
            dash_sdk::platform::Identifier,
            platform_wallet::ManagedIdentity,
        >,
        TaskError,
    > {
        #[cfg(test)]
        if self
            .inner
            .unowned_read_test_failure
            .load(std::sync::atomic::Ordering::Relaxed)
        {
            return Err(TaskError::WalletStorageNotReady);
        }

        self.inner
            .wallet_persister
            .load_unowned_identities()
            .map_err(|source| TaskError::WalletStorage {
                source: source.into(),
            })
    }

    /// The unowned identities as a manager, so a mutation keeps the bucket and
    /// its private location index consistent. Deliberately its own manager and
    /// never a wallet's: an unowned identity inside a wallet's manager is
    /// claimed by that wallet on its next flush, via the `identities` upsert's
    /// orphan-promotion COALESCE.
    fn unowned_identity_manager(&self) -> Result<platform_wallet::IdentityManager, TaskError> {
        Ok(platform_wallet::changeset::IdentityManagerStartState {
            out_of_wallet_identities: self.load_unowned_identities()?,
            wallet_identities: Default::default(),
            scan_states: Default::default(),
        }
        .into())
    }

    fn unowned_scope_persister(&self) -> platform_wallet::WalletPersister {
        platform_wallet::WalletPersister::new(
            UNOWNED_WALLET_SCOPE,
            Arc::clone(&self.inner.wallet_persister) as Arc<dyn PlatformWalletPersistence>,
        )
    }

    /// Test-only: the identity id this wallet's upstream manager resolves for
    /// `identity_id`. Upstream files managed identities by `(wallet, index)` and
    /// looks them up through a side index, so a foreign identity written into an
    /// occupied slot answers this query with the intruder's id — which is how a
    /// displacement becomes observable at all.
    #[cfg(test)]
    pub(crate) async fn resolved_managed_identity_id(
        &self,
        seed_hash: &WalletSeedHash,
        identity_id: &dash_sdk::platform::Identifier,
    ) -> Option<dash_sdk::platform::Identifier> {
        use dash_sdk::dpp::identity::accessors::IdentityGettersV0;
        let wallet = self.resolve_wallet(seed_hash).await.ok()?;
        let wallet_id = wallet.wallet_id();
        let manager = wallet.wallet_manager().read().await;
        manager
            .get_wallet_info(&wallet_id)?
            .identity_manager
            .identity(identity_id)
            .map(|managed| managed.identity.id())
    }

    /// Top up **this wallet's own** identity's credit balance from its UTXOs.
    /// Returns the post-top-up identity balance (credits) and where it comes
    /// from (see [`Self::top_up_balance_provenance`]).
    ///
    /// Only for an identity whose DET wallet link names `seed_hash`: the
    /// upstream orchestrator resolves the identity through this wallet's
    /// manager, so this method registers it there first (see
    /// [`Self::ensure_identity_managed`] for what that costs a foreign
    /// identity). An identity owned elsewhere is funded through the
    /// index-less asset-lock path instead.
    ///
    /// Wraps upstream `IdentityWallet::top_up_identity_with_funding` —
    /// upstream handles asset-lock build/broadcast, IS→CL fallback, the
    /// `TopUpIdentity` submission, and the asset-lock cleanup. The
    /// caller-side IS-proof-invalid fallback and `UnknownVersionError`
    /// retry are no longer needed.
    ///
    /// `funding` is the upstream funding selector — `FromWalletBalance`
    /// builds a fresh asset lock, `FromExistingAssetLock` resumes from a
    /// tracked outpoint.
    pub async fn top_up_identity(
        &self,
        seed_hash: &WalletSeedHash,
        identity: &dash_sdk::platform::Identity,
        funding: platform_wallet::wallet::asset_lock::AssetLockFunding,
        identity_index: u32,
        settings: Option<dash_sdk::platform::transition::put_settings::PutSettings>,
    ) -> Result<(u64, BalanceProvenance), TaskError> {
        use dash_sdk::dpp::identity::accessors::IdentityGettersV0;
        let identity_id = identity.id();
        // Held until the top-up ends, and no new funding while an earlier
        // top-up of this identity still holds a saved one in any wallet.
        let _in_progress = self.begin_identity_top_up(identity_id)?;
        let fresh = matches!(
            funding,
            platform_wallet::wallet::asset_lock::AssetLockFunding::FromWalletBalance { .. }
        );
        if fresh {
            self.ensure_no_unfinished_top_up_funding(
                seed_hash,
                identity_id,
                Some((*seed_hash, identity_index)),
            )
            .await?;
        }
        let _spend = self.begin_core_spend(seed_hash);
        self.ensure_asset_lock_within_input_cap(seed_hash, &funding)
            .await?;
        let scope = Self::hd_scope(seed_hash);
        self.inner
            .secret_access
            .with_secret_session(&scope, async |session| {
                // Run inside the session so the seed is available for
                // hardened xpub derivation (the live wallet is watch-only).
                let plaintext = session.plaintext();
                let seed = plaintext
                    .expose_hd_seed()
                    .ok_or(TaskError::WalletStateInconsistent)?;
                self.ensure_identity_funding_accounts(seed_hash, seed, identity_index)
                    .await?;
                // Op-seam guard: register the identity in the upstream manager
                // so the top-up lookup finds it, covering the unlock →
                // immediate-top-up race the reconcile subtask can lose.
                // Seed-free and idempotent.
                self.ensure_identity_managed(seed_hash, identity, identity_index)
                    .await?;
                // The wallet may have changed during the prompt.
                self.ensure_asset_lock_within_input_cap(seed_hash, &funding)
                    .await?;
                let asset_lock_signer =
                    DetSigner::from_held(session.plaintext(), self.inner.network);
                let wallet = self.resolve_wallet(seed_hash).await?;
                let balance = match wallet
                    .identity()
                    .top_up_identity_with_funding(
                        &identity_id,
                        funding,
                        &asset_lock_signer,
                        settings,
                    )
                    .await
                {
                    Ok(balance) => balance,
                    Err(error) => {
                        let mapped = map_identity_top_up_error(identity_id, error);
                        // None was held before the call, so a funding now held
                        // at the slot is the one it built: resume that one.
                        let saved = if fresh {
                            self.list_tracked_asset_locks(seed_hash)
                                .await
                                .ok()
                                .and_then(|locks| {
                                    unresolved_top_up_funding(
                                        &locks,
                                        identity_id,
                                        Some(identity_index),
                                        self.top_up_minimum_duffs(),
                                    )
                                })
                                .map(|out_point| (*seed_hash, out_point))
                        } else {
                            None
                        };
                        return Err(funding_saved_or(identity_id, mapped, saved));
                    }
                };
                let provenance =
                    Self::top_up_balance_provenance(&wallet, &identity_id, balance).await;
                Ok((balance, provenance))
            })
            .await
    }

    /// The smallest funding a top-up can be paid from, if the network rules
    /// in use give one.
    fn top_up_minimum_duffs(&self) -> Option<u64> {
        identity_topup_min_funding_duffs(self.sdk().version()).ok()
    }

    /// Refuse a new funding for a top-up of `identity_id` while any loaded
    /// wallet holds a saved funding transaction that records that identity and
    /// can still be resumed: a retry must resume it, or the identity is paid
    /// for twice; in the identity's own wallet (`owner`, its link), also one
    /// bound to its slot. One too small to pay the network fee is not waited
    /// for. The paying wallet's list must be readable; another
    /// wallet that is not loaded cannot hold a funding to resume.
    async fn ensure_no_unfinished_top_up_funding(
        &self,
        paying: &WalletSeedHash,
        identity_id: dash_sdk::platform::Identifier,
        owner: Option<(WalletSeedHash, u32)>,
    ) -> Result<(), TaskError> {
        let loaded: Vec<WalletSeedHash> = self.inner.id_map.read()?.keys().copied().collect();
        let mut wallets = Vec::with_capacity(loaded.len());
        for wallet in loaded {
            match self.list_tracked_asset_locks(&wallet).await {
                Ok(tracked) => wallets.push((wallet, tracked)),
                Err(error) if wallet == *paying => return Err(error),
                Err(_) => {}
            }
        }
        if let Some((wallet, out_point)) =
            unresolved_top_up_funding_in(&wallets, identity_id, owner, self.top_up_minimum_duffs())
        {
            return Err(TaskError::IdentityTopUpFundingExists {
                identity_id,
                wallet,
                out_point,
            });
        }
        Ok(())
    }

    /// Top up an identity this wallet does not hold, from this wallet's Core
    /// balance (a new funding transaction) or from a saved one. Returns the
    /// identity's balance after the top-up, in credits.
    ///
    /// Wraps upstream `IdentityWallet::top_up_external_identity_with_funding`:
    /// it funds from the index-less top-up account, records `identity_id` as the
    /// funding transaction's recipient before it is broadcast, so an
    /// interrupted top-up can only be resumed to that identity, and consumes
    /// the funding transaction once Platform accepts the top-up. It registers
    /// nothing in this wallet's identity state.
    ///
    /// A failure that leaves the funding transaction it built or resumed
    /// tracked unspent reports it as saved for the identity
    /// ([`TaskError::IdentityTopUpFundingSaved`], with its outpoint), so a
    /// second funding transaction is not built for it; outcomes that already
    /// say not to pay again keep their own advice. `owner` is the identity's
    /// wallet link, if it has one.
    pub async fn top_up_external_identity(
        &self,
        seed_hash: &WalletSeedHash,
        identity_id: dash_sdk::platform::Identifier,
        owner: Option<(WalletSeedHash, u32)>,
        funding: platform_wallet::wallet::asset_lock::AssetLockFunding,
    ) -> Result<u64, TaskError> {
        // Held until the top-up ends: an overlapping request for the same
        // identity would otherwise pass the checks below before this one has
        // built its funding transaction.
        let _in_progress = self.begin_identity_top_up(identity_id)?;
        // A saved funding transaction of another role, or one already spent,
        // is refused before the unlock prompt.
        if let platform_wallet::wallet::asset_lock::AssetLockFunding::FromExistingAssetLock {
            out_point,
            ..
        } = &funding
        {
            let saved = self
                .list_tracked_asset_locks(seed_hash)
                .await?
                .into_iter()
                .find(|lock| lock.out_point == *out_point);
            super::payments::unbound_topup_lock_eligible(
                saved.as_ref().map(|lock| (lock.funding_type, &lock.status)),
            )?;
        }
        // A new funding is not built while an earlier top-up of this identity
        // still holds a saved one.
        if matches!(
            funding,
            platform_wallet::wallet::asset_lock::AssetLockFunding::FromWalletBalance { .. }
        ) {
            self.ensure_no_unfinished_top_up_funding(seed_hash, identity_id, owner)
                .await?;
        }
        let _spend = self.begin_core_spend(seed_hash);
        self.ensure_asset_lock_within_input_cap(seed_hash, &funding)
            .await?;
        // The outpoint the call ends up holding: a saved one it resumes, or
        // the one it builds (reported through `on_built`).
        let resumed = match &funding {
            platform_wallet::wallet::asset_lock::AssetLockFunding::FromExistingAssetLock {
                out_point,
                ..
            } => Some(*out_point),
            _ => None,
        };
        let built = std::sync::Mutex::new(resumed);
        let scope = Self::hd_scope(seed_hash);
        self.inner
            .secret_access
            .with_secret_session(&scope, async |session| {
                let plaintext = session.plaintext();
                let seed = plaintext
                    .expose_hd_seed()
                    .ok_or(TaskError::WalletStateInconsistent)?;
                self.ensure_unbound_topup_funding_account(seed_hash, seed)
                    .await?;
                // The wallet may have changed during the prompt.
                self.ensure_asset_lock_within_input_cap(seed_hash, &funding)
                    .await?;
                let asset_lock_signer =
                    DetSigner::from_held(session.plaintext(), self.inner.network);
                let wallet = self.resolve_wallet(seed_hash).await?;
                let on_built = |out_point| {
                    *built
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(out_point);
                };
                let result = wallet
                    .identity()
                    .top_up_external_identity_with_funding(
                        &identity_id,
                        funding,
                        &asset_lock_signer,
                        None,
                        Some(&on_built),
                    )
                    .await;
                let error = match result {
                    Ok(credits) => return Ok(credits),
                    Err(error) => error,
                };
                // The funding transaction the call held is saved for the
                // identity unless the wallet released it (a broadcast refused
                // outright) or it was used. A lock list that cannot be read
                // counts as saved: the safe error is "do not pay again".
                let held = *built
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let saved = match held {
                    Some(out_point) => match self.list_tracked_asset_locks(seed_hash).await {
                        Ok(locks) => locks
                            .iter()
                            .any(|lock| lock.out_point == out_point && lock.status.is_resumable())
                            .then_some((*seed_hash, out_point)),
                        Err(_) => Some((*seed_hash, out_point)),
                    },
                    None => None,
                };
                Err(map_external_top_up_error(identity_id, error, saved))
            })
            .await
    }

    /// Where the `balance` a top-up of `identity_id` returned comes from.
    /// Upstream returns only the credits, but kept them on the identity's
    /// managed record with the height of the response, so that height is
    /// read back while the record still holds that balance. Otherwise (the
    /// record has moved on, or upstream could not keep it) the balance is
    /// confirmed but unordered.
    async fn top_up_balance_provenance(
        wallet: &platform_wallet::PlatformWallet,
        identity_id: &dash_sdk::platform::Identifier,
        balance: u64,
    ) -> BalanceProvenance {
        use dash_sdk::dpp::identity::accessors::IdentityGettersV0;
        let manager = wallet.wallet_manager().read().await;
        manager
            .get_wallet_info(&wallet.wallet_id())
            .and_then(|info| info.identity_manager.managed_identity(identity_id))
            .filter(|managed| managed.identity.balance() == balance)
            .and_then(|managed| managed.last_updated_balance_block_time)
            .map_or(BalanceProvenance::ConfirmedUnordered, |block_time| {
                BalanceProvenance::ObservedAt(block_time.height)
            })
    }

    /// Whether `address` is already revealed in this wallet's upstream
    /// platform-payment pool (account 0). This is the exact membership query the
    /// orchestrated `fund_from_asset_lock` pre-flight runs, so a `true` here
    /// means the orchestrator will accept the recipient. The pool holds only the
    /// wallet's own revealed platform addresses, so a `true` also implies
    /// ownership. No reveal side effect: an owned-but-unrevealed address reads
    /// `false`, and the caller falls back to the manual path.
    pub(crate) async fn platform_address_in_pool(
        &self,
        seed_hash: &WalletSeedHash,
        address: &dash_sdk::dpp::address_funds::PlatformAddress,
    ) -> Result<bool, TaskError> {
        use dash_sdk::dpp::address_funds::PlatformAddress;
        use dash_sdk::dpp::key_wallet::PlatformP2PKHAddress;

        let PlatformAddress::P2pkh(hash) = address else {
            return Ok(false);
        };
        let p2pkh = PlatformP2PKHAddress::new(*hash);

        let wallet = self.resolve_wallet(seed_hash).await?;
        let wallet_id = wallet.wallet_id();
        let manager = wallet.wallet_manager().read().await;
        Ok(manager
            .get_wallet_info(&wallet_id)
            .and_then(|info| {
                info.core_wallet
                    .platform_payment_managed_account_at_index(ChildIndex::ZERO)
            })
            .is_some_and(|account| account.contains_platform_address(&p2pkh)))
    }

    /// Fund wallet-owned platform addresses from a Core asset lock through the
    /// upstream orchestration pipeline.
    ///
    /// Wraps `PlatformAddressWallet::fund_from_asset_lock` — upstream owns the
    /// full recovery pipeline: asset-lock build/broadcast (for
    /// `FromWalletBalance`), `submit_with_cl_height_retry`, the InstantSend →
    /// ChainLock fallback, and `consume_asset_lock` on acceptance (so the lock
    /// is never left reusable on an ambiguous failure).
    ///
    /// Callers must pass only destination addresses already revealed in this
    /// wallet's upstream platform-payment pool (gate with
    /// [`Self::platform_address_in_pool`]) — the orchestrator's pre-flight
    /// rejects any other recipient. The `address_signer` authorises per-output
    /// witnesses; the `asset_lock_signer` signs the outer state transition
    /// against the lock's credit-output key. Neither signer copies the seed —
    /// both borrow it from the held session.
    ///
    /// `platform_account_index` selects the platform-payment account (DET uses
    /// 0). The `addresses` map must contain exactly one `None`-amount entry (the
    /// remainder recipient); the lock is consumed in full.
    // Mirrors the upstream `fund_from_asset_lock` surface; each argument is a
    // distinct, required input to that orchestrator.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn fund_platform_address(
        &self,
        seed_hash: &WalletSeedHash,
        funding: platform_wallet::wallet::asset_lock::AssetLockFunding,
        platform_account_index: u32,
        addresses: std::collections::BTreeMap<
            dash_sdk::dpp::address_funds::PlatformAddress,
            Option<dash_sdk::dpp::balances::credits::Credits>,
        >,
        fee_strategy: dash_sdk::dpp::address_funds::AddressFundsFeeStrategy,
        path_index: &PlatformPathIndex,
        settings: Option<dash_sdk::platform::transition::put_settings::PutSettings>,
    ) -> Result<(), TaskError> {
        let _spend = self.begin_core_spend(seed_hash);
        self.ensure_asset_lock_within_input_cap(seed_hash, &funding)
            .await?;
        let scope = Self::hd_scope(seed_hash);
        self.inner
            .secret_access
            .with_secret_session(&scope, async |session| {
                let plaintext = session.plaintext();
                let seed = plaintext.expose_hd_seed().ok_or(TaskError::WalletLocked)?;
                let address_signer =
                    DetPlatformSigner::from_held(seed, self.inner.network, path_index);
                // The wallet may have changed during the prompt.
                self.ensure_asset_lock_within_input_cap(seed_hash, &funding)
                    .await?;
                let asset_lock_signer =
                    DetSigner::from_held(session.plaintext(), self.inner.network);
                let wallet = self.resolve_wallet(seed_hash).await?;
                wallet
                    .platform()
                    .fund_from_asset_lock(
                        funding,
                        platform_account_index,
                        addresses,
                        fee_strategy,
                        &address_signer,
                        &asset_lock_signer,
                        settings,
                        None,
                    )
                    .await
                    .map(|_changeset| ())
                    .map_err(map_platform_address_fund_error)
            })
            .await
    }

    // UPSTREAM GAP: rs-platform-wallet has no identity-funding-account
    // registrar (sibling to register_contact_account). Contained exception —
    // key_wallet plumbing lives ONLY here, never leaks past WalletBackend.
    // Do not replicate; do not collapse the dual-insert; do not use the
    // funds-bearing API. Tracked: upstream-contribution TODO 9cdcfb25.
    //
    // `peek_next_funding_address` reads BOTH `wallet.accounts.*` (xpub
    // source) AND `wallet_info.accounts.*` (mutable managed account), so the
    // account must exist in both collections. `load()` rebuilds
    // `IdentityRegistration` from the manifest; per-index
    // `IdentityTopUp{registration_index}` enters the manifest only after a
    // register/top-up, so a reloaded already-registered identity needs this
    // re-provision. Idempotent: probes both collections and no-ops if present
    // (no error-string parsing — direct membership checks) — except when a
    // previous transient persist failure left the registration staged, which
    // this call finishes rather than reporting success on an absent row.
    //
    // `seed` must be the wallet's HD seed so the hardened account xpub can be
    // derived — the live wallet is watch-only and cannot derive hardened paths
    // itself. Mirrors the pattern in `register_contact_receiving_accounts`.
    async fn provision_identity_funding_account(
        &self,
        seed_hash: &WalletSeedHash,
        seed: &[u8; 64],
        funding: Funding,
    ) -> Result<(), TaskError> {
        use dash_sdk::dpp::key_wallet::managed_account::ManagedCoreKeysAccount;

        let wallet = self.resolve_wallet(seed_hash).await?;
        let wallet_id = wallet.wallet_id();

        // Serialise per wallet: the pending-registration set below is a
        // read-modify-write spanning an unlocked persist.
        let _provisioning = self.inner.funding_provision_locks.lock(wallet_id).await;

        #[cfg(test)]
        let _overlap = self.inner.provision_overlap.enter();

        // Everything that touches wallet state happens under the manager
        // guard; the persist below deliberately does not. `wallet_manager()`
        // hands out ONE `RwLock<WalletManager>` shared by every wallet in the
        // process, and it is write-preferring, so sleeping a retry backoff
        // under it would stall balance reads, sync callbacks and wallet
        // removal for every other wallet — upstream warns about exactly this.
        let (pending, created) = {
            let mut wm = wallet.wallet_manager().write().await;
            let (kw, info) = wm
                .get_wallet_mut_and_info_mut(&wallet_id)
                .ok_or(TaskError::WalletStateInconsistent)?;

            let in_wallet = funding.account(kw).is_some();
            let in_managed = funding.is_managed(info);

            // Registrations a previous attempt could not make durable. They
            // are rewritten below: returning success while one is outstanding
            // would leave its account live in memory and absent from the
            // manifest.
            let mut pending = self.staged_account_registrations(&wallet_id)?;
            if in_wallet && in_managed && pending.is_empty() {
                return Ok(());
            }

            if !in_wallet {
                let account_type = funding.account_type();
                // The live wallet is watch-only: calling `add_account(…, None)` would
                // try to derive a hardened path from an absent private key and fail
                // with "Watch-only wallet has no private key". Derive the xpub from a
                // short-lived seed wallet instead and pass it as `Some(xpub)`.
                let seed_wallet = self.seed_wallet(seed)?;

                let path = account_type.derivation_path(self.inner.network);

                let account_xpub =
                    seed_wallet
                        .derive_extended_public_key(&path)
                        .map_err(|source| TaskError::IdentityFundingAccountProvisionFailed {
                            source,
                        })?;

                kw.add_account(account_type, Some(account_xpub))
                    .map_err(|source| TaskError::IdentityFundingAccountProvisionFailed {
                        source,
                    })?;
            }

            let mut created = None;
            if !(in_wallet && in_managed) {
                let derived = funding
                    .account(kw)
                    .ok_or(TaskError::WalletStateInconsistent)?;
                let account_xpub = derived.account_xpub;
                let managed = ManagedCoreKeysAccount::from_account(derived).map_err(|source| {
                    TaskError::IdentityFundingAccountProvisionFailed { source }
                })?;
                info.core_wallet
                    .accounts
                    .insert_keys_bearing_account(managed)
                    .map_err(|source| TaskError::IdentityFundingAccountProvisionFailed {
                        source,
                    })?;
                pending.insert(funding, account_xpub);
                created = Some(funding);
            }

            (pending, created)
        };

        // In test builds the write goes through a fault-injecting decorator
        // that is inert until a test arms it; production talks to the
        // persister directly.
        #[cfg(not(test))]
        let persister: &dyn PlatformWalletPersistence = self.inner.wallet_persister.as_ref();
        #[cfg(test)]
        let injector = super::persist_fault_test_support::PersistFaultInjector::new(
            &self.inner.wallet_persister,
            &self.inner.persist_faults,
        );
        #[cfg(test)]
        let persister: &dyn PlatformWalletPersistence = &injector;

        // Persist the registrations. `load()` rebuilds `Wallet.accounts` from
        // `account_registrations` alone, and the upstream creator that would
        // normally write these rows skips them once both in-memory collections
        // hold the account — which they do by the time it runs, because of the
        // inserts above. Without this the account is memory-only: a restart
        // between an asset-lock broadcast and its consumption cannot re-derive
        // the credit-output path, stranding the lock and its funds.
        let entries: Vec<AccountRegistrationEntry> = pending
            .iter()
            .map(|(funding, account_xpub)| AccountRegistrationEntry {
                account_type: funding.account_type(),
                account_xpub: *account_xpub,
            })
            .collect();

        let failure = match persist_account_registrations(persister, wallet_id, &entries).await {
            // Only the entries this call actually wrote stop being pending.
            // Another call's marker is not this call's to clear.
            Ok(()) => {
                let written: Vec<Funding> = pending.keys().copied().collect();
                return self.clear_staged_account_registrations(&wallet_id, &written);
            }
            Err(failure) => failure,
        };

        // Keep the accounts only when the write is still worth retrying AND
        // that intent was actually recorded. A marker we could not write is a
        // silent dead end: the account would stay in memory with nothing
        // scheduled to persist it, and the next call would early-return
        // success on a row that is not there.
        let recoverable = matches!(failure, RegistrationPersistFailure::Staged(_))
            && match self.mark_account_registrations_staged(wallet_id, &pending) {
                Ok(()) => true,
                Err(e) => {
                    tracing::error!(
                        wallet = %hex::encode(wallet_id),
                        error = ?e,
                        "could not record a pending identity-funding registration; dropping the account so a retry rebuilds it"
                    );
                    false
                }
            };

        if let (false, Some(created)) = (recoverable, created) {
            // Only the account this call created is known not to be durable,
            // so only it leaves memory — otherwise the presence guards would
            // short-circuit a persist that never happened. Entries inherited
            // from an earlier attempt keep both their account and their
            // marker: this failure says nothing about them, a foreign flush
            // may already have committed them, and the next attempt rewrites
            // them either way. Evicting on their behalf would drop an account
            // that can be on disk.
            self.evict_funding_account(&wallet, wallet_id, created)
                .await;
            if let Err(e) = self.clear_staged_account_registrations(&wallet_id, &[created]) {
                tracing::error!(
                    wallet = %hex::encode(wallet_id),
                    error = ?e,
                    "could not clear a pending identity-funding registration after a terminal persist failure"
                );
            }
        }

        Err(failure.into_task_error())
    }

    /// Drop a funding account this call created but could not persist, from
    /// both in-memory collections, so the next attempt re-creates and
    /// re-persists it.
    ///
    /// Re-acquires the manager guard, which was released for the persist.
    /// Removing unconditionally is sound because the per-wallet provisioning
    /// lock is still held, so no concurrent provisioning can have re-created
    /// this account in the meantime. An xpub comparison could not establish
    /// that in any case: the xpub is a deterministic derivation from the seed
    /// and the account's path, so a concurrent provisioning of the same
    /// account yields the identical value.
    async fn evict_funding_account(
        &self,
        wallet: &Arc<platform_wallet::PlatformWallet>,
        wallet_id: WalletId,
        funding: Funding,
    ) {
        let mut wm = wallet.wallet_manager().write().await;
        let Some((kw, info)) = wm.get_wallet_mut_and_info_mut(&wallet_id) else {
            return;
        };
        funding.remove(kw, info);
    }

    /// The funding accounts whose registration a previous attempt could not
    /// make durable, with the account xpub each one still needs written.
    fn staged_account_registrations(
        &self,
        wallet_id: &WalletId,
    ) -> Result<std::collections::BTreeMap<Funding, ExtendedPubKey>, TaskError> {
        Ok(self
            .inner
            .buffered_account_registrations
            .lock()?
            .get(wallet_id)
            .cloned()
            .unwrap_or_default())
    }

    /// Record registrations for the next provisioning attempt on this wallet
    /// to rewrite, instead of early-returning success on absent rows.
    fn mark_account_registrations_staged(
        &self,
        wallet_id: WalletId,
        pending: &std::collections::BTreeMap<Funding, ExtendedPubKey>,
    ) -> Result<(), TaskError> {
        let mut buffered = self.inner.buffered_account_registrations.lock()?;

        // Declining for a wallet that is gone is what keeps a pending
        // registration from outliving it — `forget_wallet_local_state` is the
        // synchronous cleanup path and cannot take the (async) provisioning
        // lock, so a call already inside its retry window can reach this point
        // after the removal has pruned. A same-seed re-import recomputes the
        // identical `WalletId` and would inherit the leftover.
        //
        // The `wallets` read below is taken while this pending-set guard is
        // held; removal takes the two the other way round, so it must not hold
        // its `wallets` guard across its prune (noted at that site).
        //
        // Sound for every interleaving because removal drops the wallet from
        // `Inner::wallets` BEFORE pruning here, and this liveness check is
        // taken while holding the pending-set lock the prune also needs:
        // seeing the wallet still present means the prune has not run yet and
        // must wait for this lock, so it will remove what is inserted below;
        // seeing it absent means the removal already happened and there is
        // nothing worth recording.
        if !self.inner.wallets.read()?.contains_key(&wallet_id) {
            tracing::debug!(
                wallet = %hex::encode(wallet_id),
                "declining to record a pending identity-funding registration for a removed wallet"
            );
            return Ok(());
        }

        buffered
            .entry(wallet_id)
            .or_default()
            .extend(pending.iter().map(|(f, x)| (*f, *x)));
        Ok(())
    }

    /// Record a pending funding-account registration through the real
    /// bookkeeping path, so a test can drive the ordering a concurrent
    /// provisioning would produce without racing it.
    #[cfg(test)]
    pub(crate) fn record_pending_account_registration_for_test(
        &self,
        wallet_id: WalletId,
        registration_index: u32,
        account_xpub: ExtendedPubKey,
    ) -> Result<(), TaskError> {
        let registration_index =
            ChildIndex::new(registration_index).map_err(crate::database::WalletError::from)?;
        let pending =
            std::collections::BTreeMap::from([(Funding::TopUp(registration_index), account_xpub)]);
        self.mark_account_registrations_staged(wallet_id, &pending)
    }

    /// Forget the given registrations, once they are durable or definitively
    /// lost. Scoped to `keys` rather than the whole wallet: a concurrent
    /// attempt's pending registration is not this call's to forget, and
    /// dropping it would leave that account in memory with nothing left to
    /// rewrite it.
    fn clear_staged_account_registrations(
        &self,
        wallet_id: &WalletId,
        keys: &[Funding],
    ) -> Result<(), TaskError> {
        let mut pending = self.inner.buffered_account_registrations.lock()?;
        let std::collections::btree_map::Entry::Occupied(mut entry) = pending.entry(*wallet_id)
        else {
            return Ok(());
        };
        for key in keys {
            entry.get_mut().remove(key);
        }
        if entry.get().is_empty() {
            entry.remove();
        }
        Ok(())
    }

    /// Provision the identity-registration funding account and the per-
    /// identity top-up funding account for the given wallet identity index.
    /// Idempotent; safe to call before every asset-lock and on every reload.
    ///
    /// `seed` must be held for the duration of this call (obtained from
    /// `SecretPlaintext::expose_hd_seed` inside a `with_secret_session` scope).
    pub async fn ensure_identity_funding_accounts(
        &self,
        seed_hash: &WalletSeedHash,
        seed: &[u8; 64],
        registration_index: u32,
    ) -> Result<(), TaskError> {
        let registration_index =
            ChildIndex::new(registration_index).map_err(crate::database::WalletError::from)?;
        self.provision_identity_funding_account(seed_hash, seed, Funding::Registration)
            .await?;
        self.provision_identity_funding_account(seed_hash, seed, Funding::TopUp(registration_index))
            .await
    }

    /// The provisioned identity-funding account for `account_type`, as seen by
    /// the two collections that must both hold it.
    ///
    /// `peek_next_funding_address` reads the account xpub from
    /// `Wallet.accounts` and the address pool from the managed collection, so
    /// a restore that repopulates only one side leaves funding broken. Returns
    /// `None` when the key-wallet side has no such account.
    #[cfg(test)]
    pub(crate) async fn identity_funding_account(
        &self,
        seed_hash: &WalletSeedHash,
        account_type: dash_sdk::dpp::key_wallet::AccountType,
    ) -> Result<Option<FundingAccountView>, TaskError> {
        use dash_sdk::dpp::key_wallet::AccountType;

        let wallet = self.resolve_wallet(seed_hash).await?;
        let wallet_id = wallet.wallet_id();
        let wm = wallet.wallet_manager().read().await;
        let (kw, info) = wm
            .get_wallet_and_info(&wallet_id)
            .ok_or(TaskError::WalletStateInconsistent)?;

        let (derived, managed) = match account_type {
            AccountType::IdentityRegistration => (
                kw.accounts.identity_registration.as_ref(),
                info.core_wallet.accounts.identity_registration.is_some(),
            ),
            AccountType::IdentityTopUp { registration_index } => (
                kw.accounts.identity_topup.get(&registration_index),
                info.core_wallet
                    .accounts
                    .identity_topup
                    .contains_key(&registration_index),
            ),
            AccountType::IdentityTopUpNotBoundToIdentity => (
                kw.accounts.identity_topup_not_bound.as_ref(),
                info.core_wallet.accounts.identity_topup_not_bound.is_some(),
            ),
            _ => return Err(TaskError::WalletStateInconsistent),
        };

        Ok(derived.map(|account| FundingAccountView {
            account_type: account.account_type,
            account_xpub: account.account_xpub,
            managed,
        }))
    }

    /// Provision the index-less top-up funding account — the credit-output
    /// source for topping up an identity this wallet does not own. Idempotent;
    /// `seed` must be held for the duration of the call.
    pub(crate) async fn ensure_unbound_topup_funding_account(
        &self,
        seed_hash: &WalletSeedHash,
        seed: &[u8; 64],
    ) -> Result<(), TaskError> {
        self.provision_identity_funding_account(seed_hash, seed, Funding::TopUpNotBound)
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use platform_wallet::changeset::ClientStartState;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// Counts the writes [`persist_account_registrations`] issues, answering
    /// the inline-commit question however the test asks it to.
    struct CountingPersister {
        commits_inline: bool,
        stores: AtomicUsize,
        flushes: AtomicUsize,
    }

    impl CountingPersister {
        fn new(commits_inline: bool) -> Self {
            Self {
                commits_inline,
                stores: AtomicUsize::new(0),
                flushes: AtomicUsize::new(0),
            }
        }
    }

    impl PlatformWalletPersistence for CountingPersister {
        fn store_commits_inline(&self) -> bool {
            self.commits_inline
        }

        fn store(
            &self,
            _wallet_id: WalletId,
            _changeset: PlatformWalletChangeSet,
        ) -> Result<(), PersistenceError> {
            self.stores.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }

        fn flush(&self, _wallet_id: WalletId) -> Result<(), PersistenceError> {
            self.flushes.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }

        fn load(&self) -> Result<ClientStartState, PersistenceError> {
            unimplemented!("the registration write never loads")
        }
    }

    fn one_entry() -> Vec<AccountRegistrationEntry> {
        // A BIP32 serialized xpub: version, depth, parent fingerprint, child
        // number, chain code, then the compressed point (secp256k1's
        // generator, so the key itself is valid).
        let mut raw = Vec::with_capacity(78);
        raw.extend_from_slice(&[0x04, 0x88, 0xB2, 0x1E]);
        raw.push(0);
        raw.extend_from_slice(&[0u8; 4]);
        raw.extend_from_slice(&[0u8; 4]);
        raw.extend_from_slice(&[1u8; 32]);
        raw.extend_from_slice(&[
            0x02, 0x79, 0xBE, 0x66, 0x7E, 0xF9, 0xDC, 0xBB, 0xAC, 0x55, 0xA0, 0x62, 0x95, 0xCE,
            0x87, 0x0B, 0x07, 0x02, 0x9B, 0xFC, 0xDB, 0x2D, 0xCE, 0x28, 0xD9, 0x59, 0xF2, 0x81,
            0x5B, 0x16, 0xF8, 0x17, 0x98,
        ]);
        let xpub = ExtendedPubKey::decode(&raw).expect("decode a well-formed xpub");
        vec![AccountRegistrationEntry {
            account_type: dash_sdk::dpp::key_wallet::AccountType::IdentityRegistration,
            account_xpub: xpub,
        }]
    }

    /// A backend whose `store` commits inline gets exactly one write. The
    /// follow-up `flush` would add no durability, and the per-wallet buffer it
    /// adopts would let an unrelated writer's terminal failure discard a
    /// registration already on disk.
    #[tokio::test]
    async fn an_inline_committing_store_is_the_whole_write() {
        let persister = CountingPersister::new(true);
        persist_account_registrations(&persister, [7u8; 32], &one_entry())
            .await
            .map_err(|failure| failure.into_task_error())
            .expect("an unfaulted write must succeed");

        assert_eq!(
            persister.stores.load(Ordering::SeqCst),
            1,
            "the registration must reach disk in exactly one `store`",
        );
        assert_eq!(
            persister.flushes.load(Ordering::SeqCst),
            0,
            "a `store` that commits inline must not be followed by a `flush`",
        );
    }

    /// A backend that only buffers is flushed, in the same attempt: without
    /// it the registration would be reported durable while still in memory.
    #[tokio::test]
    async fn a_buffering_store_is_completed_by_a_flush() {
        let persister = CountingPersister::new(false);
        persist_account_registrations(&persister, [7u8; 32], &one_entry())
            .await
            .map_err(|failure| failure.into_task_error())
            .expect("an unfaulted write must succeed");

        assert_eq!(
            persister.stores.load(Ordering::SeqCst),
            1,
            "the entries must be supplied once per attempt",
        );
        assert_eq!(
            persister.flushes.load(Ordering::SeqCst),
            1,
            "nothing is durable on a buffering backend until the flush that \
             completes the same attempt",
        );
    }
}
