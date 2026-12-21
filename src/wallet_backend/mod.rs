//! The wallet orchestration seam.
//!
//! `WalletBackend` wraps the upstream `PlatformWalletManager` and is the
//! orchestration layer for everything wallet-related — seed-snapshot
//! ownership, the identity-funding-account chokepoint, and signer
//! construction. It is NOT a type-translation layer: project invariant
//! **M-PLATFORM-WALLET-FIRST-PARTY** allows `platform_wallet`,
//! `key_wallet`, and `platform_wallet_storage` types to appear freely on
//! its public surface. Callers route through `WalletBackend` for the
//! orchestration value, not because the upstream types are hidden.
//!
//! Boundaries that still hold (responsibility, not type leak):
//! 1. No upstream types in DET's SQLite schema (`database/`).
//! 2. No upstream types in MCP tool schemas (`src/mcp/tools/**`).
//! 3. No raw upstream `Display` in user-facing strings — upstream errors
//!    go to `BannerHandle::with_details(e)` only.
//!
//! `Clone` is `O(1)` via `Arc<Inner>` (M-SERVICES-CLONE); the type is
//! `Send + Sync`. See
//! `docs/ai-design/2026-05-18-platform-wallet-migration/backend-architecture.md`.

#[cfg(any(test, feature = "bench"))]
pub mod auth_pubkey_cache;
#[cfg(not(any(test, feature = "bench")))]
pub(crate) mod auth_pubkey_cache;
mod auto_accept;
mod avatar_cache;
mod contact_profile_cache;
mod coordinator_gate;
mod dashpay;
mod det_platform_signer;
mod det_signer;
mod event_bridge;
#[cfg(any(test, feature = "bench"))]
pub mod hydration;
#[cfg(not(any(test, feature = "bench")))]
pub(crate) mod hydration;
pub mod identity_key_store;
#[cfg(any(test, feature = "bench"))]
pub mod identity_meta;
#[cfg(not(any(test, feature = "bench")))]
pub(crate) mod identity_meta;
mod identity_ops;
mod kv;
#[cfg(test)]
pub(crate) mod kv_test_support;
#[cfg(test)]
pub(crate) mod leak_test_support;
mod loader;
mod payments;
#[cfg(test)]
pub(crate) mod persist_fault_test_support;
pub mod platform_compatibility;
pub(crate) mod poison;
mod protocol_refresh;
pub mod secret_access;
pub mod secret_prompt;
pub mod secret_seam;
mod shielded;
mod sidecar;
#[cfg(any(test, feature = "bench"))]
pub mod single_key;
#[cfg(not(any(test, feature = "bench")))]
pub(crate) mod single_key;
pub mod single_key_entry;
mod snapshot;
mod spend_activity;
mod token_balance;
mod tokens;
mod versioned_bincode;
#[cfg(any(test, feature = "bench"))]
pub mod wallet_context;
#[cfg(not(any(test, feature = "bench")))]
pub(crate) mod wallet_context;
#[cfg(any(test, feature = "bench"))]
pub mod wallet_meta;
#[cfg(not(any(test, feature = "bench")))]
pub(crate) mod wallet_meta;
#[cfg(any(test, feature = "bench"))]
pub mod wallet_seed_store;
#[cfg(not(any(test, feature = "bench")))]
pub(crate) mod wallet_seed_store;

pub use dashpay::DashpayView;
pub(crate) use dashpay::{
    ContactRequestActionKind, ContactRequestActionPhase, derive_contact_info_encryption_keys,
    derive_contact_xpub_material,
};

pub(crate) use det_platform_signer::{DetPlatformSigner, PlatformPathIndex};
pub(crate) use det_signer::{DetSigner, DetSignerError};
pub use identity_key_store::IdentityKeyView;
pub use identity_meta::IdentityMetaView;
pub use secret_access::{
    PromptMeta, SecretAccess, SecretLease, SecretPlaintext, SecretSession, VerifiedIdentityPassword,
};
pub use secret_prompt::{
    NullSecretPrompt, RememberPolicy, SecretPrompt, SecretPromptCancelled, SecretPromptReply,
    SecretPromptRequest, SecretPromptRetry, SecretScope,
};
pub use secret_seam::SecretSeam;
pub(crate) use tokens::{TokenActionCommon, TokenActor};

use coordinator_gate::CoordinatorGate;
use dash_sdk::dpp::key_wallet::ChildIndex;
use identity_ops::Funding;
pub(crate) use identity_ops::fold_fetched_identity;

pub use auth_pubkey_cache::AuthPubkeyCacheView;
pub use avatar_cache::AvatarCacheView;
pub use contact_profile_cache::{CachedContactProfile, ContactProfileCacheView};
pub use event_bridge::EventBridge;
pub(crate) use kv::network_prefix;
pub use kv::{DetKv, DetScope, KvAdapterError, SCHEMA_VERSION as KV_SCHEMA_VERSION};
pub use loader::LoadedWallets;
pub use payments::AssetLockMaxAmountQuote;
pub use single_key::SingleKeyView;
use snapshot::SnapshotStore;
pub use snapshot::{
    AssetLockInputState, DetUtxo, DetWalletBalance, TransactionHistoryStatus, WalletSnapshot,
};
use token_balance::TokenBalanceStore;
pub use token_balance::UpstreamTokenBalances;
pub use wallet_meta::WalletMetaView;
pub use wallet_seed_store::WalletSeedView;

/// Test-only detector for overlapping identity-funding provisioning.
///
/// Counts concurrent entries into the provisioning body and remembers the
/// high-water mark, so a test can assert that two calls on one wallet are
/// serialised instead of racing over the shared pending-registration set.
/// Counts globally, so tests that use it must drive a single wallet.
#[cfg(test)]
#[derive(Default)]
pub(crate) struct ProvisionOverlap {
    in_flight: std::sync::atomic::AtomicUsize,
    high_water: std::sync::atomic::AtomicUsize,
}

#[cfg(test)]
impl ProvisionOverlap {
    /// Record an entry; the returned guard records the matching exit.
    fn enter(&self) -> ProvisionOverlapGuard<'_> {
        use std::sync::atomic::Ordering;
        let now = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
        self.high_water.fetch_max(now, Ordering::SeqCst);
        ProvisionOverlapGuard { owner: self }
    }

    /// Greatest number of provisioning calls observed in flight at once.
    pub(crate) fn high_water(&self) -> usize {
        self.high_water.load(std::sync::atomic::Ordering::SeqCst)
    }
}

#[cfg(test)]
struct ProvisionOverlapGuard<'a> {
    owner: &'a ProvisionOverlap,
}

#[cfg(test)]
impl Drop for ProvisionOverlapGuard<'_> {
    fn drop(&mut self) {
        self.owner
            .in_flight
            .fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    }
}

/// Why a requested token-balance sync ended without a fresh pass.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum TokenBalanceSyncError {
    /// Chain sync is not running or stopped during the call, so upstream may
    /// have skipped the pass.
    SyncStopped,
    /// This backend's masternode list has not synced, so a proof-verifying
    /// read would fail and get the queried node banned.
    MasternodesNotReady,
    /// Upstream's own pass outlasted the wait for it.
    UpstreamPassStillRunning,
    /// The pass finished with a mix of read and unread watch sets.
    NotRead {
        unread: Vec<dash_sdk::platform::Identifier>,
        read: Vec<dash_sdk::platform::Identifier>,
    },
}

/// Whether DET's stops left upstream identity sync admitting passes: even
/// means open, odd means a stop closed it. Every stop raises the value, so a
/// refresh sees a stop that began and ended during its call. Callers hold the
/// start/stop lifecycle lock.
#[derive(Debug, Default)]
pub(crate) struct TokenSyncAdmission {
    state: AtomicU64,
    /// Shutdown seals upstream identity sync for good.
    sealed: AtomicBool,
    /// A stop left identity sync draining: reopen once it has drained.
    reopen_deferred: AtomicBool,
}

impl TokenSyncAdmission {
    fn close(&self) {
        self.reopen_deferred.store(false, Ordering::SeqCst);
        self.state.fetch_or(1, Ordering::SeqCst);
        self.state.fetch_add(2, Ordering::SeqCst);
    }

    fn seal(&self) {
        self.sealed.store(true, Ordering::SeqCst);
        self.close();
    }

    /// Call only after identity sync drained, which reopens upstream's gate
    /// unless shutdown sealed it.
    fn reopen(&self) {
        if !self.sealed.load(Ordering::SeqCst) {
            self.state.fetch_and(!1, Ordering::SeqCst);
        }
    }

    fn current(&self) -> u64 {
        self.state.load(Ordering::SeqCst)
    }

    fn defer_reopen(&self) {
        self.reopen_deferred.store(true, Ordering::SeqCst);
    }

    /// Reopen after a stop whose identity sync drained only later. Callers
    /// hold the start/stop lifecycle lock.
    fn reopen_if_deferred(&self, drained: bool) {
        if drained && self.reopen_deferred.swap(false, Ordering::SeqCst) {
            self.reopen();
        }
    }
}

async fn read_token_snapshot_if_admitted<T>(
    admission: &TokenSyncAdmission,
    admitted: u64,
    read: impl std::future::Future<Output = T>,
) -> Result<T, TokenBalanceSyncError> {
    let snapshot = read.await;
    if admitted & 1 == 1 || admission.current() != admitted {
        return Err(TokenBalanceSyncError::SyncStopped);
    }
    Ok(snapshot)
}

/// How often a refresh checks whether upstream's own pass has finished.
const UPSTREAM_PASS_POLL: std::time::Duration = std::time::Duration::from_millis(100);

/// How long a refresh waits for upstream's own pass; shorter than the
/// request timeout, so an abandoned refresh stops polling on its own.
const UPSTREAM_PASS_WAIT_LIMIT: std::time::Duration = std::time::Duration::from_secs(60);

/// Run one upstream token-balance pass (`sync_now`) that sees the current
/// watch lists, first waiting out any pass upstream's own loop is running,
/// unless a DET stop closes identity sync before or during the call. Waits at
/// most `wait_limit`. Returns the `baseline` read right before the pass that ran.
async fn run_token_balance_sync_if_idle<
    IsSyncing,
    Baseline,
    BaselineFuture,
    T,
    SyncNow,
    SyncFuture,
    R,
>(
    mut is_syncing: IsSyncing,
    mut baseline: Baseline,
    mut sync_now: SyncNow,
    pass_ran: impl Fn(&R) -> bool,
    admission: &TokenSyncAdmission,
    wait_limit: std::time::Duration,
) -> Result<(T, R), TokenBalanceSyncError>
where
    IsSyncing: FnMut() -> bool,
    Baseline: FnMut() -> BaselineFuture,
    BaselineFuture: std::future::Future<Output = T>,
    SyncNow: FnMut() -> SyncFuture,
    SyncFuture: std::future::Future<Output = R>,
{
    let admitted = admission.current();
    let stopped = || admission.current() != admitted;
    if admitted & 1 == 1 {
        return Err(TokenBalanceSyncError::SyncStopped);
    }
    let deadline = tokio::time::Instant::now() + wait_limit;
    // A concurrent upstream pass may take the slot after the idle check.
    // Retry while it is busy; admission also covers DET's stops.
    loop {
        while is_syncing() {
            if stopped() {
                return Err(TokenBalanceSyncError::SyncStopped);
            }
            if tokio::time::Instant::now() >= deadline {
                return Err(TokenBalanceSyncError::UpstreamPassStillRunning);
            }
            tokio::time::sleep(UPSTREAM_PASS_POLL).await;
        }
        if stopped() {
            return Err(TokenBalanceSyncError::SyncStopped);
        }
        let read = baseline().await;
        if stopped() {
            return Err(TokenBalanceSyncError::SyncStopped);
        }
        let summary = sync_now().await;
        if stopped() {
            return Err(TokenBalanceSyncError::SyncStopped);
        }
        if pass_ran(&summary) {
            return Ok((read, summary));
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(TokenBalanceSyncError::UpstreamPassStillRunning);
        }
        tokio::time::sleep(UPSTREAM_PASS_POLL).await;
    }
}

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use dash_async::{ShutdownReport, WorkerStatus};
use dash_sdk::Sdk;
use dash_sdk::dash_spv::client::config::MempoolStrategy;
use dash_sdk::dash_spv::types::ValidationMode;
use dash_sdk::dash_spv::{ClientConfig, DevnetConfig};
use dash_sdk::dpp::dashcore::Network;
use platform_wallet::error::PlatformWalletError;
use platform_wallet::manager::{PlatformWalletManager, WalletWorker};
use platform_wallet_storage::secrets::{SecretStore, SecretStoreError};
use platform_wallet_storage::{SqlitePersister, SqlitePersisterConfig};

use crate::backend_task::BackendTaskSuccessResult;
use crate::backend_task::TaskResult;
use crate::backend_task::error::{TaskError, WalletTransactionHistoryError};
use crate::context::AppContext;
use crate::context::connection_status::ConnectionStatus;
use crate::model::selected_identity::SelectedIdentity;
use crate::model::selected_wallet::SelectedWallet;
use crate::model::wallet::meta::wallet_label;
use crate::model::wallet::{PlatformAddressEntry, WalletSeedHash};
use crate::utils::egui_mpsc::SenderAsync;

/// Which side of a contact relationship
/// [`WalletBackend::record_contact_request`] writes into the local
/// wallet-manager. Selects the upstream `add_*_contact_request` call and the
/// warning wording for the missing-managed-identity case.
#[derive(Clone, Copy)]
enum ContactRequestRecord {
    /// Our outgoing request — recorded into `sent_contact_requests`.
    Sent,
    /// A peer's incoming request — recorded into `incoming_contact_requests`.
    Incoming,
}

#[derive(Debug)]
enum StartFlightError {
    Failed(Arc<PlatformWalletError>),
    Superseded,
}

type StartFlightOutcome = Result<(), StartFlightError>;

#[derive(Debug, Default)]
struct StartFlight {
    begun: AtomicBool,
    outcome: tokio::sync::OnceCell<StartFlightOutcome>,
}

/// Shared-result latch guarding chain-sync startup. The upstream
/// `SpvRuntime::spawn_run_loop` unconditionally spawns a fresh run loop per
/// call, so [`WalletBackend::start`] joins concurrent callers onto one flight
/// and reuses its outcome without spawning a second loop.
#[derive(Debug)]
struct StartLatch {
    current: std::sync::Mutex<Arc<StartFlight>>,
    lifecycle: tokio::sync::Mutex<()>,
}

impl Default for StartLatch {
    fn default() -> Self {
        Self {
            current: std::sync::Mutex::new(Arc::new(StartFlight::default())),
            lifecycle: tokio::sync::Mutex::new(()),
        }
    }
}

impl StartLatch {
    fn flight(&self) -> Arc<StartFlight> {
        Arc::clone(
            &self
                .current
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()),
        )
    }

    fn is_current(&self, flight: &Arc<StartFlight>) -> bool {
        Arc::ptr_eq(
            &self
                .current
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()),
            flight,
        )
    }

    async fn claim(&self, flight: &Arc<StartFlight>) -> Option<tokio::sync::MutexGuard<'_, ()>> {
        let lifecycle = self.lifecycle.lock().await;
        self.is_current(flight).then_some(lifecycle)
    }

    /// Whether the latch has been triggered.
    fn is_started(&self) -> bool {
        self.flight().begun.load(Ordering::SeqCst)
    }

    /// Re-arm the latch with a fresh flight for the next start attempt.
    fn reset(&self) {
        *self
            .current
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Arc::new(StartFlight::default());
    }

    /// Re-arm only if `flight` is still current, preserving a newer reset.
    fn reset_if_current(&self, flight: &Arc<StartFlight>) {
        let mut current = self
            .current
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if Arc::ptr_eq(&current, flight) {
            *current = Arc::new(StartFlight::default());
        }
    }
}

/// Default BIP-44 account index for wallet receive/send operations. DET has
/// always operated account 0; multi-account support is out of P2 scope.
const DEFAULT_BIP44_ACCOUNT: u32 = 0;

/// The Platform Payment account shielding from Platform draws on. Its Max is
/// quoted against the same account.
pub(crate) const SHIELD_FROM_BALANCE_PAYMENT_ACCOUNT: u32 = 0;

/// Number of times [`WalletBackend::resolve_registered_wallet`] re-probes the
/// upstream wallet manager before concluding a wallet is genuinely absent.
/// Tolerates the brief window where a concurrent registration has created the
/// wallet upstream but the manager has not finished exposing it via
/// `get_wallet` — the loser of that race must not spuriously fail.
const REGISTRATION_RESOLVE_RETRIES: u32 = 50;

/// Delay between the re-probes counted by [`REGISTRATION_RESOLVE_RETRIES`].
/// Fifty tries at 20ms bound the wait below one second in the (rare)
/// genuinely-absent case while covering slower concurrent registrations.
const REGISTRATION_RESOLVE_BACKOFF: std::time::Duration = std::time::Duration::from_millis(20);

/// Upstream `WalletId` = `SHA256(root_xpub || root_chain_code)`, distinct
/// from DET's `WalletSeedHash` = `SHA256(seed_bytes)`. The map is the bridge:
/// populated once per wallet at registration, read by every DET-keyed call.
type WalletId = [u8; 32];
const MAX_PERSISTED_TRANSACTION_SKIP_CONTEXTS: usize = 5;

#[derive(Debug, Default)]
struct PersistedTransactionHydration {
    hydrated_rows: usize,
    skipped_rows: usize,
}

fn record_persisted_transaction_skip(
    skipped_rows: &mut usize,
    sampled_contexts: &mut Vec<String>,
    context: impl FnOnce() -> String,
) {
    *skipped_rows = skipped_rows.saturating_add(1);
    if sampled_contexts.len() < MAX_PERSISTED_TRANSACTION_SKIP_CONTEXTS {
        sampled_contexts.push(context());
    }
}

/// Per-wallet platform-address warm-start seed: `(seed_hash, owned
/// [`PlatformAddressEntry`] list, optional (timestamp, height) cursor)`.
type PlatformWarmStartSeed = Vec<(
    WalletSeedHash,
    Vec<PlatformAddressEntry>,
    Option<(u64, u64)>,
)>;

type RegistrationFlightOutcome = Result<(), Arc<TaskError>>;

struct RegistrationFlight {
    outcome: tokio::sync::OnceCell<RegistrationFlightOutcome>,
}

impl RegistrationFlight {
    fn new() -> Self {
        Self {
            outcome: tokio::sync::OnceCell::new(),
        }
    }
}

/// Releases an identity's claim on an in-progress top-up from another wallet's
/// funding when dropped.
struct IdentityTopUpGuard {
    running: Arc<std::sync::Mutex<std::collections::BTreeSet<dash_sdk::platform::Identifier>>>,
    identity_id: dash_sdk::platform::Identifier,
}

impl Drop for IdentityTopUpGuard {
    fn drop(&mut self) {
        self.running
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&self.identity_id);
    }
}

struct Inner {
    pwm: PlatformWalletManager<SqlitePersister>,
    /// Native persistence handle for operations the manager does not expose,
    /// including DET metadata and durable deletion. At this pin, the manager's
    /// `remove_wallet` only evicts runtime state.
    wallet_persister: Arc<SqlitePersister>,
    /// Display-only snapshot store (balance/tx/utxo), pushed by the
    /// `EventBridge`. See [`snapshot`]. DISPLAY-ONLY — never feeds coin
    /// selection (A04 fund-safety gate).
    snapshots: Arc<SnapshotStore>,
    /// Lock-free per-`(identity, token)` balance snapshot, refreshed off the
    /// UI thread from the upstream `IdentitySyncManager` and read on the
    /// frame thread via [`Self::token_balances`]. See [`token_balance`].
    token_balances: Arc<TokenBalanceStore>,
    token_sync_admission: TokenSyncAdmission,
    /// `WalletSeedHash` → upstream `WalletId`. See [`WalletId`].
    id_map: std::sync::RwLock<std::collections::BTreeMap<WalletSeedHash, WalletId>>,
    /// Wallet unlocks, bootstraps, shielded binds, payments and lazy legacy
    /// secret re-wraps (shared with [`SecretAccess`]) hold shared access.
    /// Clear Database holds exclusive access from before the shielded reset
    /// until it finishes deleting keys and wallets.
    shielded_lifecycle: Arc<tokio::sync::RwLock<()>>,
    #[cfg(test)]
    shielded_bind_test_barrier: std::sync::Mutex<Option<Arc<tokio::sync::Barrier>>>,
    #[cfg(test)]
    registration_attempts: std::sync::atomic::AtomicUsize,
    #[cfg(test)]
    node_import_fixture: std::sync::Mutex<Option<(bool, dash_sdk::platform::Identifier, bool)>>,
    #[cfg(test)]
    registration_test_barrier: std::sync::Mutex<Option<Arc<tokio::sync::Barrier>>>,
    #[cfg(test)]
    registration_test_pause: std::sync::Mutex<Option<Arc<tokio::sync::Barrier>>>,
    #[cfg(test)]
    clear_test_pause: std::sync::Mutex<Option<Arc<tokio::sync::Barrier>>>,
    #[cfg(test)]
    unlock_test_pause: std::sync::Mutex<Option<Arc<std::sync::Barrier>>>,
    #[cfg(test)]
    shielded_admission_requests: std::sync::atomic::AtomicUsize,
    #[cfg(test)]
    registration_test_failure: std::sync::atomic::AtomicBool,
    #[cfg(test)]
    bounded_shutdowns: Arc<std::sync::atomic::AtomicUsize>,
    #[cfg(test)]
    clear_shielded_test_error: std::sync::Mutex<Option<PlatformWalletError>>,
    #[cfg(test)]
    clear_shielded_test_coordinator_missing: std::sync::atomic::AtomicBool,
    #[cfg(test)]
    clear_shielded_test_refusal: std::sync::atomic::AtomicBool,
    #[cfg(test)]
    forget_wallet_local_state_test_failure: std::sync::atomic::AtomicBool,
    /// Runs once at the end of [`WalletBackend::forget_all_wallets_local`],
    /// standing in for a writer that lands while the wallets are still loaded.
    #[cfg(test)]
    after_forget_all_test_hook: std::sync::Mutex<Option<Box<dyn FnOnce() + Send>>>,
    /// Injected persister faults for the identity-funding account
    /// registration write. Inert until a test arms it.
    #[cfg(test)]
    persist_faults: persist_fault_test_support::PersistFaults,
    #[cfg(test)]
    provision_overlap: ProvisionOverlap,
    /// Per-wallet serialisation for identity-funding provisioning. See
    /// [`identity_ops::FundingProvisionLocks`].
    funding_provision_locks: identity_ops::FundingProvisionLocks,
    /// Registrations with uncertain durability, rewritten before funding can proceed.
    /// Retained after terminal retries too; cleared on successful write or wallet removal.
    buffered_account_registrations: std::sync::Mutex<
        std::collections::BTreeMap<
            WalletId,
            std::collections::BTreeMap<Funding, dash_sdk::dpp::key_wallet::bip32::ExtendedPubKey>,
        >,
    >,
    /// Forces the next unowned-scope read to fail, so a test can tell a
    /// wallet-store failure apart from a mirror upstream genuinely refused.
    #[cfg(test)]
    unowned_read_test_failure: std::sync::atomic::AtomicBool,
    /// Drops the next unowned-scope write, reproducing upstream's swallowed
    /// persist failure — it logs and returns `Ok(())` — which reaches DET as a
    /// mirror that is simply absent.
    #[cfg(test)]
    swallow_next_unowned_write: std::sync::atomic::AtomicBool,
    /// Drops the next unowned-scope removal, reproducing upstream's swallowed
    /// deletion persist — it logs and returns the removed identity anyway —
    /// which leaves the withdrawn row on disk.
    #[cfg(test)]
    swallow_next_unowned_removal: std::sync::atomic::AtomicBool,
    /// Per-wallet shared-result flights for upstream registration. Every caller
    /// that joins an active flight awaits the same success or typed error.
    registration_flights:
        std::sync::Mutex<std::collections::BTreeMap<WalletSeedHash, Arc<RegistrationFlight>>>,
    /// Request-wide async locks for paid DashPay actions. The Hub and legacy
    /// DashPay screens have separate UI state, so backend serialization is the
    /// final guard against two callers paying for the same request concurrently.
    dashpay_request_action_locks: dashpay::ContactRequestActionLocks,
    /// Failed profile timestamp writes, retried locally without another broadcast.
    profile_timestamps: dashpay::ProfileTimestamps,
    /// Cache of `Arc<PlatformWallet>` keyed by `WalletId`, populated at
    /// registration. Lets sync code reach an upstream wallet handle without an
    /// async hop (e.g. DashPay address-pool scanning).
    wallets: std::sync::RwLock<
        std::collections::BTreeMap<WalletId, Arc<platform_wallet::PlatformWallet>>,
    >,
    /// Optional peer `host:port` for Devnet/Regtest or a user-selected local
    /// node. `None` ⇒ DNS-seed discovery (Mainnet/Testnet default).
    peer: Option<std::net::SocketAddr>,
    /// Devnet name dash-spv requires at startup and puts in its user agent;
    /// `None` off Devnet. Genesis and quorum settings do not depend on it.
    devnet_name: Option<String>,
    network: Network,
    /// Disposable per-network chain cache: `<data_dir>/spv/<network>/`.
    spv_storage_dir: std::path::PathBuf,
    /// The durable wallet database this backend's persister opened. See
    /// [`wallet_database_path`].
    wallet_database_path: std::path::PathBuf,
    /// Serializes DashPay address-index increments across the process. The
    /// `DetKv` adapter has no atomic read-modify-write primitive, so the
    /// `dashpay_increment_send_index` path takes this mutex around its
    /// get-then-put cycle. Contention is negligible — outgoing-payment
    /// dispatch is user-initiated and rare relative to lock acquisition
    /// cost.
    dashpay_address_index_lock: std::sync::Mutex<()>,
    /// Serialises read-modify-writes of this network's identity-auth
    /// public-key cache blobs (see [`AuthPubkeyCacheView::update`]). This
    /// backend's views are the only writers of its network's entries, so a
    /// per-backend lock covers every writer. Held only for a synchronous
    /// KV read/write — never across an `.await`.
    auth_pubkey_cache_lock: std::sync::Mutex<()>,
    /// Encrypted secret vault. Holds imported single-key WIFs
    /// (`single_key_priv.*` labels, see [`single_key`]) and HD-wallet
    /// BIP-39 seeds (`seed.raw.v1`, with `envelope.v1` only during migration,
    /// under `WalletId(seed_hash)`; see [`wallet_seed_store`]).
    /// [`Self::secret_access`] decrypts seeds
    /// just-in-time from this vault for each signing operation; no
    /// long-lived plaintext seed cache exists.
    secret_store: Arc<SecretStore>,
    /// Cross-network app-level k/v store at `<data_dir>/det-app.sqlite`.
    /// Backs the DET-owned wallet-metadata sidecar (alias / `is_main` /
    /// `core_wallet_name`) — see [`wallet_meta`] (T-W-00). Shared with
    /// `AppContext::app_kv` so settings and wallet meta both write into
    /// the same persister.
    app_kv: Arc<DetKv>,
    wallet_context: Arc<crate::wallet_backend::wallet_context::WalletContext>,
    /// The just-in-time secret chokepoint. Constructed over the same
    /// [`Self::secret_store`] with the host-chosen [`SecretPrompt`]; seeded
    /// with prompt-copy metadata at hydration. Every signing / derivation
    /// consumer obtains plaintext through this — HD seeds via
    /// [`SecretScope::HdSeed`], imported keys via [`SecretScope::SingleKey`]
    /// — so no long-lived plaintext seed or single-key cache exists.
    secret_access: SecretAccess,
    /// Guards [`WalletBackend::start`] so chain sync spawns exactly once.
    /// See [`StartLatch`].
    start_latch: StartLatch,
    /// Quorum-readiness gate for the Platform/identity sync coordinators.
    /// Shared with the `EventBridge`: `start` arms it, the bridge fires it when
    /// the masternode list reaches `Synced`. See [`CoordinatorGate`].
    coordinator_gate: Arc<CoordinatorGate>,
    protocol_refresh: protocol_refresh::ProtocolRefresh,
    app_context: std::sync::Weak<AppContext>,
    /// Frame-loop result channel, used by [`WalletBackend::start`] to nudge
    /// `AppState` to run the all-wallets identity sweep once Platform is ready.
    /// A cheap owned clone of the same sender the `EventBridge` holds.
    task_result_sender: SenderAsync<TaskResult>,
    /// Operations that can take or release Core input reservations; keys the
    /// Core send and asset-lock Max quotes. See [`spend_activity`].
    spend_activity: Arc<spend_activity::SpendActivity>,
    /// Shields from Platform in flight; keys the shield-from-Platform Max
    /// quote. See [`spend_activity`].
    platform_shield_activity: Arc<spend_activity::SpendActivity>,
    /// Identities with a top-up from another wallet's funding in progress, so
    /// two overlapping requests cannot both build a funding transaction for
    /// the same identity.
    top_ups_in_progress:
        Arc<std::sync::Mutex<std::collections::BTreeSet<dash_sdk::platform::Identifier>>>,
}

/// The single wallet entry point. See module docs.
#[derive(Clone)]
pub struct WalletBackend {
    inner: Arc<Inner>,
}

/// Outcome of the [`WalletBackend::forget_all_wallets_local`] "delete all local
/// data" sweep: the upstream wallet ids whose watch-only persistor rows still
/// need async removal, plus every delete failure so the caller reports a
/// partial wipe instead of a false success.
pub(crate) struct ClearAllOutcome {
    pub(crate) upstream_ids: Vec<WalletId>,
    /// Every HD wallet the sweep reached; their auth-pubkey caches need a
    /// final [`WalletBackend::forget_auth_pubkey_caches`] once they are unloaded.
    pub(crate) hd_seed_hashes: Vec<WalletSeedHash>,
    pub(crate) failures: Vec<TaskError>,
}

impl std::fmt::Debug for WalletBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WalletBackend")
            .field("network", &self.inner.network)
            .finish_non_exhaustive()
    }
}

/// File name of the cross-network app database in the data directory.
pub(crate) const APP_DATABASE_FILE: &str = "det-app.sqlite";

/// The cross-network app k/v database: `<data_dir>/det-app.sqlite`.
pub(crate) fn app_database_path(data_dir: &Path) -> std::path::PathBuf {
    data_dir.join(APP_DATABASE_FILE)
}

/// Every network, via an exhaustive match: a new [`Network`] variant fails to
/// compile here until each caller (e.g. the deletion deny-list) is reviewed.
pub(crate) fn all_networks() -> [Network; 4] {
    let _exhaustive = |network: Network| match network {
        Network::Mainnet | Network::Testnet | Network::Devnet | Network::Regtest => (),
    };
    [
        Network::Mainnet,
        Network::Testnet,
        Network::Devnet,
        Network::Regtest,
    ]
}

/// The durable per-network wallet database: `<data_dir>/det-<network>.sqlite`.
///
/// A sibling of `det-app.sqlite`, deliberately outside `<data_dir>/spv/<network>/`
/// — that directory holds the disposable, resyncable chain cache, while this file
/// holds irreplaceable wallet, identity, and asset-lock state. `data_dir` is
/// created and locked down at boot, so no directory work happens here.
/// Test seam for pausing and observing a wallet backend build.
#[cfg(test)]
#[derive(Debug, Default)]
pub(crate) struct BuildTestHooks {
    /// When set, the build signals it once its upstream manager exists, then
    /// waits for good, standing in for a slow initialization.
    pub(crate) pause_initialization: std::sync::Mutex<Option<Arc<tokio::sync::Notify>>>,
    /// Bounded teardowns that finished for backends built by this context.
    pub(crate) bounded_shutdowns: Arc<std::sync::atomic::AtomicUsize>,
}

/// Upper bound for [`WalletBackend::shutdown_bounded`].
const BOUNDED_SHUTDOWN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

pub(crate) fn wallet_database_path(data_dir: &Path, network: Network) -> std::path::PathBuf {
    data_dir.join(format!("det-{}.sqlite", network_prefix(network)))
}

/// Parent of every network's [`spv_storage_dir`], `<data_dir>/spv/`.
pub(crate) fn spv_root_dir(data_dir: &Path) -> std::path::PathBuf {
    data_dir.join("spv")
}

/// The per-network chain-sync (SPV) cache directory, `<data_dir>/spv/<network>/`.
///
/// The single definition shared by the backend (which creates it), the network
/// clear (which empties it) and the deletion chokepoint (which confines that clear
/// to it).
pub(crate) fn spv_storage_dir(data_dir: &Path, network: Network) -> std::path::PathBuf {
    spv_root_dir(data_dir).join(network_prefix(network))
}

/// The devnet name dash-spv needs, from the configured `devnet_name`: `None`
/// off Devnet or when unset, and without Core's `devnet-` datadir prefix.
fn spv_devnet_name_from(network: Network, configured: Option<&str>) -> Option<String> {
    if network != Network::Devnet {
        return None;
    }
    let name = configured?.trim();
    let name = name.strip_prefix("devnet-").unwrap_or(name);
    (!name.is_empty()).then(|| name.to_string())
}

/// Attach the `DevnetConfig` dash-spv requires before it connects, and the
/// user agent with the `devnet.devnet-<name>` suffix Dash Core peers check
/// during the handshake. The name selects no chain parameters: genesis comes
/// from the network, and no quorum override is set. No change when
/// `devnet_name` is `None`.
fn with_devnet_identity(config: ClientConfig, devnet_name: Option<&str>) -> ClientConfig {
    let Some(name) = devnet_name else {
        return config;
    };
    let devnet = DevnetConfig::new(name.to_string());
    let user_agent = devnet.user_agent(dash_sdk::dash_spv::VERSION);
    config.with_devnet(devnet).with_user_agent(user_agent)
}

/// The upstream shielded coordinator's store,
/// `<data_dir>/det-<network>-shielded.sqlite` — the sibling of
/// [`wallet_database_path`] holding all Orchard state.
pub(crate) fn shielded_database_path(data_dir: &Path, network: Network) -> std::path::PathBuf {
    data_dir.join(format!("det-{}-shielded.sqlite", network_prefix(network)))
}

fn protocol_refresh_action(context: std::sync::Weak<AppContext>) -> impl Fn() + Send + Sync {
    move || {
        if let Some(ctx) = context.upgrade() {
            ctx.queue_platform_protocol_refresh();
        }
    }
}

impl WalletBackend {
    pub(crate) fn sdk(&self) -> &Sdk {
        self.inner.pwm.sdk()
    }

    /// Whether upstream refused to save wallet sync data during this run.
    /// Once set it stays set until the backend is rebuilt: the saved sync
    /// height is held back and the missing range is scanned again on the next
    /// start.
    pub(crate) fn sync_fault_detected(&self) -> bool {
        self.inner.pwm.sync_fault_detected()
    }

    /// Construct the backend: open the upstream SQLite persister, build the
    /// `PlatformWalletManager` with the DET `EventBridge`, then register every
    /// persisted wallet via [`Self::load_from_persistor_seedless`] (per
    /// registration, upstream `create_wallet_from_seed_bytes` also rehydrates
    /// persisted identity/address state — see g2-mock-boundary.md §G2.1 and the
    /// upstream-reality note in the P2 recommendation).
    ///
    /// Does NOT start chain sync — call [`Self::start`] after construction.
    pub async fn new(
        ctx: &Arc<AppContext>,
        sdk: Arc<Sdk>,
        connection_status: Arc<ConnectionStatus>,
        task_result_sender: SenderAsync<TaskResult>,
        prompt: Arc<dyn SecretPrompt>,
    ) -> Result<Self, TaskError> {
        let network = ctx.network;
        let spv_storage_dir = Self::resolve_spv_storage_dir(ctx.data_dir(), network)?;
        let wallet_database_path = wallet_database_path(ctx.data_dir(), network);

        let persister_config = SqlitePersisterConfig::new(wallet_database_path.clone());
        let persister = Arc::new(platform_compatibility::open(persister_config)?);
        // Reuse the vault handle `AppContext` already opened at boot. The file
        // backend holds an exclusive advisory lock for the handle's lifetime,
        // so opening a second handle here would fail with `AlreadyLocked` — and
        // `register_wallet` must be able to write seed-envelope sidecars through
        // the same handle before the backend is wired.
        let secret_store = ctx.secret_store();

        let snapshots = Arc::new(SnapshotStore::new());

        let coordinator_gate = Arc::new(CoordinatorGate::default());

        let bridge = Arc::new(EventBridge::new(
            network,
            connection_status,
            task_result_sender.clone(),
            Arc::clone(&snapshots),
            Arc::clone(&coordinator_gate),
            event_bridge::PushSnapshots {
                // The shielded sync-completed callback writes per-wallet balances
                // into AppContext's frame-safe snapshot.
                shielded_balances: Arc::clone(&ctx.shielded_balances),
                // Platform-address push writer: the platform address sync-completed
                // callback writes per-wallet owned-only balances into AppContext's
                // frame-safe snapshot.
                platform_balances: Arc::clone(&ctx.platform_balances),
                // ...and the matching `(timestamp, height)` sync-cursor snapshot that
                // drives the "Addresses synced" status label.
                platform_sync_cursors: Arc::clone(&ctx.platform_sync_cursors),
            },
        ));

        // From here on the manager runs its wallet-event adapter, so every
        // failure below tears it down through `Self::shutdown_bounded`, never a
        // plain drop.
        let pwm = PlatformWalletManager::new(sdk, Arc::clone(&persister), bridge);

        let peer = Self::spv_primary_peer_socket(ctx, network);
        let devnet_name = Self::spv_devnet_name(ctx, network);

        let app_kv = ctx.app_kv();

        // The JIT chokepoint shares the same encrypted vault and is given the
        // host-chosen prompt (egui host in the GUI, `NullSecretPrompt`
        // headless). Wave C migrates consumers onto it; constructed now so
        // the prompt round-trips and the seam is live.
        let wallet_context = ctx.wallet_context().clone();
        let shielded_lifecycle = Arc::new(tokio::sync::RwLock::new(()));
        let secret_access = SecretAccess::with_wallet_context(
            Arc::clone(&secret_store),
            prompt,
            network,
            Arc::clone(&wallet_context),
            Arc::clone(&shielded_lifecycle),
        );

        let backend = Self {
            inner: Arc::new(Inner {
                pwm,
                wallet_persister: persister,
                snapshots,
                token_balances: Arc::new(TokenBalanceStore::new()),
                token_sync_admission: TokenSyncAdmission::default(),
                id_map: std::sync::RwLock::new(std::collections::BTreeMap::new()),
                shielded_lifecycle,
                #[cfg(test)]
                shielded_bind_test_barrier: std::sync::Mutex::new(None),
                #[cfg(test)]
                registration_attempts: std::sync::atomic::AtomicUsize::new(0),
                #[cfg(test)]
                node_import_fixture: std::sync::Mutex::new(None),
                #[cfg(test)]
                registration_test_barrier: std::sync::Mutex::new(None),
                #[cfg(test)]
                registration_test_pause: std::sync::Mutex::new(None),
                #[cfg(test)]
                clear_test_pause: std::sync::Mutex::new(None),
                #[cfg(test)]
                unlock_test_pause: std::sync::Mutex::new(None),
                #[cfg(test)]
                shielded_admission_requests: std::sync::atomic::AtomicUsize::new(0),
                #[cfg(test)]
                registration_test_failure: std::sync::atomic::AtomicBool::new(false),
                #[cfg(test)]
                bounded_shutdowns: Arc::clone(&ctx.test_wallet_backend_hooks.bounded_shutdowns),
                #[cfg(test)]
                clear_shielded_test_error: std::sync::Mutex::new(None),
                #[cfg(test)]
                clear_shielded_test_coordinator_missing: std::sync::atomic::AtomicBool::new(false),
                #[cfg(test)]
                clear_shielded_test_refusal: std::sync::atomic::AtomicBool::new(false),
                #[cfg(test)]
                forget_wallet_local_state_test_failure: std::sync::atomic::AtomicBool::new(false),
                #[cfg(test)]
                after_forget_all_test_hook: std::sync::Mutex::new(None),
                #[cfg(test)]
                persist_faults: persist_fault_test_support::PersistFaults::default(),
                #[cfg(test)]
                provision_overlap: ProvisionOverlap::default(),
                funding_provision_locks: identity_ops::FundingProvisionLocks::default(),
                buffered_account_registrations: std::sync::Mutex::new(
                    std::collections::BTreeMap::new(),
                ),
                #[cfg(test)]
                unowned_read_test_failure: std::sync::atomic::AtomicBool::new(false),
                #[cfg(test)]
                swallow_next_unowned_write: std::sync::atomic::AtomicBool::new(false),
                #[cfg(test)]
                swallow_next_unowned_removal: std::sync::atomic::AtomicBool::new(false),
                registration_flights: std::sync::Mutex::new(std::collections::BTreeMap::new()),
                dashpay_request_action_locks: dashpay::ContactRequestActionLocks::default(),
                profile_timestamps: dashpay::ProfileTimestamps::default(),
                wallets: std::sync::RwLock::new(std::collections::BTreeMap::new()),
                peer,
                devnet_name,
                network,
                spv_storage_dir,
                wallet_database_path,
                dashpay_address_index_lock: std::sync::Mutex::new(()),
                auth_pubkey_cache_lock: std::sync::Mutex::new(()),
                secret_store,
                wallet_context,
                app_kv,
                secret_access,
                start_latch: StartLatch::default(),
                coordinator_gate,
                protocol_refresh: protocol_refresh::ProtocolRefresh::default(),
                app_context: Arc::downgrade(ctx),
                task_result_sender,
                spend_activity: Arc::default(),
                platform_shield_activity: Arc::default(),
                top_ups_in_progress: Arc::default(),
            }),
        };

        let initialize = async {
            #[cfg(test)]
            let pause = ctx
                .test_wallet_backend_hooks
                .pause_initialization
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone();
            #[cfg(test)]
            if let Some(reached) = pause {
                reached.notify_one();
                std::future::pending::<()>().await;
            }

            // Wire the upstream shielded coordinator into the manager.
            //
            // Uses a dedicated SQLite file (`det-<network>-shielded.sqlite`) owned
            // entirely by the upstream coordinator — the single source of truth for
            // all Orchard state. The coordinator starts empty — no wallets are bound
            // until `ensure_shielded_bound` runs (on wallet unlock). Subsequent
            // calls with the same path are idempotent (upstream no-ops).
            let path = shielded_database_path(ctx.data_dir(), network);
            backend
                .inner
                .pwm
                .configure_shielded(&path)
                .await
                .map_err(|source| TaskError::ShieldedStoreOpenFailed {
                    path: std::path::absolute(&path).unwrap_or(path),
                    source: Arc::new(source),
                })?;

            // T-W-01 cold-boot: rebuild the wallet context's HD registry from the wallet-meta +
            // seed-envelope sidecars before the loader runs. The legacy
            // `db.get_wallets` row → `Wallet` mapping moved here once the
            // sidecars became the authoritative source. `register_persisted_wallets`
            // expects the wallet context's HD registry to be populated so it can re-provision
            // identity funding accounts (a5538dc8) for every persisted
            // identity, so hydration must precede registration.
            backend.hydrate_context_wallets(ctx)?;

            backend.register_persisted_wallets(ctx).await
        };
        // Closing the app stops the build at its next await. Stopping there
        // is safe: no step here writes the wallet database itself. Opening
        // the shielded store is synchronous, and the persisted-wallet load
        // only reads.
        // Whatever the load left half-done lives only in this manager, and
        // the manager is torn down below.
        let cancellation_token = ctx.subtasks.cancellation_token.clone();
        let initialized = tokio::select! {
            biased;
            _ = cancellation_token.cancelled() => Err(TaskError::TaskManagerShuttingDown),
            initialized = initialize => initialized,
        };
        if let Err(error) = initialized {
            backend.shutdown_bounded().await;
            return Err(error);
        }

        Ok(backend)
    }

    /// Forget cached secrets and tear the backend down through the upstream
    /// shutdown, bounded by [`BOUNDED_SHUTDOWN_TIMEOUT`].
    ///
    /// Use it instead of dropping the backend: the upstream manager's `Drop`
    /// only cancels its wallet-event adapter and may lose buffered events.
    /// [`Self::shutdown`] stops chain sync, drains the sync passes and joins
    /// the adapter. A backend that never started has only the adapter to
    /// drain. One that started and overruns the bound is reported. A later
    /// shutdown, such as the app's exit drain for a registered context, joins
    /// what is left.
    pub(crate) async fn shutdown_bounded(&self) {
        self.forget_all_secrets();
        match tokio::time::timeout(BOUNDED_SHUTDOWN_TIMEOUT, self.shutdown()).await {
            Ok(()) => {
                #[cfg(test)]
                self.inner
                    .bounded_shutdowns
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
            Err(_) => tracing::warn!(
                timeout_secs = BOUNDED_SHUTDOWN_TIMEOUT.as_secs(),
                "Wallet backend teardown timed out; continuing"
            ),
        }
    }

    /// Refill the wallet context's HD and imported-key registries from the
    /// sidecars for the active network, in one [`WalletContext::hydrate`]
    /// call ordered with metadata writers. Idempotent: persisted metadata is
    /// republished, while wallet handles already registered (e.g. created
    /// during the current process before the backend was wired) are kept —
    /// sidecar wallets only fill gaps, so live handles are never replaced.
    ///
    /// [`WalletContext::hydrate`]: wallet_context::WalletContext::hydrate
    ///
    /// Called once during [`Self::new`] (cold boot) and again by the
    /// `finish_unwire` migration after it populates the sidecars on first boot
    /// (F140) — at `new` time the sidecars are still empty, so without the
    /// post-migration re-run migrated wallets stay invisible until the second
    /// restart.
    pub(crate) fn hydrate_context_wallets(&self, ctx: &Arc<AppContext>) -> Result<(), TaskError> {
        self.inner.wallet_context.hydrate(|| {
            let view = self.single_key();
            Ok(crate::wallet_backend::wallet_context::WalletHydration {
                single: view.list_persisted(),
                single_wallets: view.hydrate_wallets_from_storage(),
                wallets: hydration::hydrate_hd_wallets_from_views(
                    &self.wallet_seeds(),
                    &WalletMetaView::new(&self.inner.app_kv),
                    ctx.network,
                )?,
                hd: self.load_wallet_metadata()?,
            })
        })?;
        ctx.has_wallet.store(
            ctx.wallet_context().has_any_wallet(),
            std::sync::atomic::Ordering::Relaxed,
        );
        Ok(())
    }

    /// Run the seedless load to bring back persisted wallets watch-only.
    /// Identity-funding re-provision is deferred to the asset-lock chokepoint
    /// (which obtains the seed just-in-time), so this pass loads, logs, and
    /// raises a warning banner for any skipped wallet.
    async fn register_persisted_wallets(&self, ctx: &Arc<AppContext>) -> Result<(), TaskError> {
        let outcome = self.load_from_persistor_seedless(ctx).await?;
        tracing::info!(
            loaded = outcome.loaded.len(),
            "Persisted-wallet load pass complete"
        );

        // `load()` rebuilds `IdentityRegistration` from the manifest, but
        // per-index `IdentityTopUp{registration_index}` enters the manifest
        // only after a register/top-up, so a reloaded already-registered
        // identity lacks it. Re-deriving needs the seed (absent under seedless
        // load), so every identity asset lock re-provisions at the
        // `create_asset_lock_proof` chokepoint. Nothing to do at load time.
        for seed_hash in &outcome.loaded {
            tracing::debug!(
                wallet = %hex::encode(seed_hash),
                "Deferring identity-funding provision to the asset-lock chokepoint (seed obtained just-in-time)"
            );
        }
        Ok(())
    }

    /// Seedless watch-only load over the upstream PR #3692 rehydration
    /// API. One `load_from_persistor()` call rebuilds every wallet **the
    /// persistor already holds** as a watch-only entry (no seed touched);
    /// each registered upstream `WalletId` is then resolved to its DET
    /// [`WalletSeedHash`] by matching the loaded wallet's BIP44 account
    /// xpub against the `xpub_encoded` DET persisted in its sidecar.
    ///
    /// READ-ONLY: this does not register wallets. A wallet absent from the
    /// persistor (never created/imported under the W1/W2 writers, or
    /// post-reset) is not loaded here — it is registered by
    /// [`Self::register_wallet_from_seed`] (W1) or
    /// [`Self::ensure_upstream_registered`] (W2) the next time its seed is
    /// in hand, after which this path rebuilds it on subsequent boots.
    ///
    /// Fund-routing gate (HIGH): a loaded wallet whose BIP44 account
    /// xpub matches **no** sidecar entry is rejected — never registered,
    /// never displayed. The match is the published-xpub == scanned-xpub
    /// invariant by construction: the watch-only wallet is rebuilt from
    /// the persisted account manifest, and DET keys off the same
    /// account xpub it published at create time.
    ///
    /// Idempotent: the upstream `load_from_persistor()` rejects a wallet
    /// that is already registered, so it runs only when the manager is
    /// empty. A re-run (relaunch simulation, migration replay) re-resolves
    /// the already-registered wallets without a second upstream load.
    ///
    /// No upstream type escapes this method: `WalletId` / `PlatformWallet`
    /// are mapped to [`LoadedWallets`] (DET [`WalletSeedHash`]) before
    /// returning.
    pub(super) async fn load_from_persistor_seedless(
        &self,
        ctx: &Arc<AppContext>,
    ) -> Result<LoadedWallets, TaskError> {
        // 1. Build the account-xpub -> WalletSeedHash bridge from DET's
        //    sidecars. Seedless: `xpub_encoded` is the persisted
        //    `m/44'/coin'/0'` account xpub (see model/wallet/meta.rs).
        let bridge: std::collections::HashMap<Vec<u8>, WalletSeedHash> = self
            .wallet_meta()
            .list(ctx.network)
            .into_iter()
            .filter(|(_, meta)| !meta.xpub_encoded.is_empty())
            .map(|(seed_hash, meta)| (meta.xpub_encoded, seed_hash))
            .collect();

        // 2. One persister load pass, only when the manager is empty. Any
        //    load failure is fatal: the upstream API returns `Result<(), _>`,
        //    so `Err` is the only failure signal. On a re-run the manager
        //    already holds the wallets, so the upstream load (which rejects
        //    duplicates) is skipped and only the resolution below runs.
        if self.inner.pwm.wallet_ids().await.is_empty() {
            use platform_wallet::changeset::{PersistenceError, PersistenceErrorKind};

            self.inner
                .pwm
                .load_from_persistor()
                .await
                .map_err(|source| match source {
                    source @ PlatformWalletError::PersisterLoad(PersistenceError::Backend {
                        kind: PersistenceErrorKind::Fatal,
                        ..
                    }) => TaskError::WalletLocalDataLoadFailed {
                        source: Arc::new(source),
                    },
                    source => TaskError::WalletBackend {
                        source: Arc::new(source),
                    },
                })?;
        }

        // 3. Resolve every currently-registered wallet to its DET seed
        //    hash via the fund-routing gate, registering it in the
        //    DET-keyed maps. Driven off the manager's live wallet set so
        //    the path is identical on first load and re-run.
        let mut loaded = Vec::new();
        for wallet_id in self.inner.pwm.wallet_ids().await {
            let Some(pw) = self.inner.pwm.get_wallet(&wallet_id).await else {
                tracing::warn!(
                    wallet_id = %hex::encode(wallet_id),
                    "Registered wallet not retrievable from manager; skipping"
                );
                continue;
            };

            // Fund-routing gate: resolve the DET seed hash by matching
            // the loaded wallet's BIP44 account xpub against the bridge.
            // An unmatched wallet is rejected.
            let account_xpub = self.bip44_account_xpub_encoded(&pw).await;
            let Some(seed_hash) = account_xpub.as_ref().and_then(|x| bridge.get(x).copied()) else {
                tracing::warn!(
                    wallet_id = %hex::encode(wallet_id),
                    "Loaded wallet xpub matches no persisted DET wallet; rejecting (fund-routing gate)"
                );
                continue;
            };

            self.inner.id_map.write()?.insert(seed_hash, wallet_id);
            self.inner
                .wallets
                .write()?
                .insert(wallet_id, Arc::clone(&pw));
            self.inner
                .snapshots
                .register_wallet(seed_hash, wallet_id, pw);
            self.hydrate_persisted_transactions_nonfatal(&wallet_id);
            self.inner.snapshots.recompute(&wallet_id);
            tracing::debug!(
                wallet = %hex::encode(seed_hash),
                "Watch-only wallet registered with backend (seedless)"
            );
            loaded.push(seed_hash);
        }

        Ok(LoadedWallets { loaded })
    }

    /// `ExtendedPubKey::encode()` bytes of the loaded watch-only wallet's
    /// BIP44 account 0 xpub, or `None` when the wallet has no BIP44
    /// account. Read seedlessly off the rebuilt watch-only manifest.
    async fn bip44_account_xpub_encoded(
        &self,
        pw: &platform_wallet::PlatformWallet,
    ) -> Option<Vec<u8>> {
        let guard = pw.state().await;
        bip44_account0_xpub(guard.wallet().accounts.all_accounts()).map(|x| x.encode().to_vec())
    }

    /// Build a short-lived signable wallet from the raw HD `seed`, with the
    /// default account set, so hardened account xpubs and the `WalletId` can be
    /// derived — the live wallet is watch-only and cannot derive hardened paths
    /// itself. Callers read only the derived public material; the seed is
    /// borrowed from an open secret session and never retained here.
    fn seed_wallet(
        &self,
        seed: &[u8; 64],
    ) -> Result<dash_sdk::dpp::key_wallet::wallet::Wallet, TaskError> {
        use dash_sdk::dpp::key_wallet::wallet::Wallet as UpstreamWallet;
        use dash_sdk::dpp::key_wallet::wallet::initialization::WalletAccountCreationOptions;
        UpstreamWallet::from_seed_bytes(
            *seed,
            self.inner.network,
            WalletAccountCreationOptions::Default,
        )
        .map_err(|source| TaskError::SeedWalletBuildFailed { source })
    }

    /// The upstream `WalletId = SHA256(root_xpub ‖ chaincode)` and BIP44
    /// account-0 xpub bytes for the given seed, computed WITHOUT registering.
    ///
    /// Builds the same `key_wallet::Wallet` the upstream
    /// `create_wallet_from_seed_bytes` builds internally and reads its
    /// already-computed `wallet_id` (the idempotency probe key) and account
    /// xpub (the fund-routing gate's expected value). DET cannot derive the
    /// `WalletId` from its sidecar account xpub — BIP44 hardens every level
    /// above the account — so the seed is required; this is only ever called
    /// where the seed is already in hand.
    fn upstream_identity_from_seed(
        &self,
        seed: &[u8; 64],
    ) -> Result<(WalletId, Vec<u8>), TaskError> {
        let wallet = self.seed_wallet(seed)?;
        let account_xpub = bip44_account0_xpub(wallet.accounts.all_accounts())
            .map(|x| x.encode().to_vec())
            // A freshly-built default wallet always has its BIP44 account 0;
            // its absence is an internal inconsistency, not an xpub mismatch.
            .ok_or(TaskError::WalletStateInconsistent)?;
        Ok((wallet.wallet_id, account_xpub))
    }

    // TODO: receive-address reuse (tracked by TC-012). Two consecutive
    //   `next_receive_address()` calls return the SAME address: upstream
    //   `next_unused` returns the lowest UNUSED receive address until it is
    //   actually used on-chain — funds-safe BIP-44 keypool behavior, but not the
    //   "fresh address each call" UX the Receive flow wants. The fix is a
    //   reserve-on-hand-out API that must propagate three layers before DET can
    //   adopt it:
    //     1. dashpay/rust-dashcore#818 "feat(key-wallet): reserve receive
    //        addresses on hand-out" — adds `next_unused_and_reserve`
    //        (+ reserve/release/sweep). MERGED and present in the pinned rev;
    //        `AddressPool::next_unused` (DET's path) stays non-reserving —
    //        it now returns the lowest `is_available()` (neither used nor
    //        reserved) address, which equals the old lowest-unused for DET
    //        because DET never reserves.
    //     2. dashpay/platform — surface it as
    //        `CoreWallet::next_receive_address_and_reserve_for_account`. NOT
    //        yet present; the pinned rev's `next_receive_address_for_account`
    //        still calls the old non-reserving path.
    //     3. DET — bump the platform dep, then switch
    //        `next_receive_address()` to the reserving variant.
    //   Until all three land, `next_receive_address` stays on `next_unused`
    //   (funds-safe) and tc_012's "advances each call" assertion is pinned
    //   PENDING; tc_012b's gap-window funds-safety assertion stays active.
    /// Register a wallet with the upstream SPV backend from its seed, so the
    /// upstream persistor is populated and the wallet's addresses are watched
    /// (W1 — create/import write path; regression fix).
    ///
    /// The upstream `create_wallet_from_seed_bytes` is the only writer to the
    /// `det-<network>.sqlite` persistor; the seedless cold-boot loader only
    /// reads it. Without this call nothing ever populates the persistor, so a
    /// fresh / reset / migrated install never watches the wallet and received
    /// funds stay invisible at 100% sync.
    ///
    /// `birth_height_override` is the SPV scan-window floor — `None` scans from
    /// the current tip (fresh wallet), `Some(0)` from genesis (imported/
    /// recovered wallet that may already hold funds). See
    /// [`crate::model::wallet::birth_height`].
    ///
    /// Idempotent: a wallet already in the upstream manager is a no-op, and an
    /// upstream `WalletAlreadyExists` is mapped to `Ok` so a W1/W2 race never
    /// double-watches. The `seed` is borrowed for the call only and never
    /// parked.
    pub(crate) async fn register_wallet_from_seed(
        &self,
        seed_hash: &WalletSeedHash,
        seed: &[u8; 64],
        birth_height_override: Option<u32>,
    ) -> Result<(), TaskError> {
        use dash_sdk::dpp::key_wallet::wallet::initialization::WalletAccountCreationOptions;
        use platform_wallet::error::PlatformWalletError;

        // Idempotency probe: if this seed's wallet is already registered in the
        // DET maps, there is nothing to do — never re-register, never
        // double-watch. The cheap `seed_hash` lookup runs FIRST so the common
        // already-registered case (W1 and W2 can both fire per boot) skips the
        // expensive seed derivation in `upstream_identity_from_seed`.
        if self.inner.id_map.read()?.contains_key(seed_hash) {
            tracing::debug!(
                wallet = %hex::encode(seed_hash),
                "Wallet already registered with backend; skipping upstream register"
            );
            return Ok(());
        }

        // Not registered: derive the upstream identity (BIP32 from the seed)
        // now, since the resolve / create paths below both need it.
        let (wallet_id, expected_account_xpub) = self.upstream_identity_from_seed(seed)?;

        if self.inner.pwm.get_wallet(&wallet_id).await.is_some() {
            // Present upstream but absent from the DET maps (e.g. a prior
            // partial run): resolve it into the maps without a second create.
            return self
                .resolve_registered_wallet(*seed_hash, wallet_id, &expected_account_xpub)
                .await;
        }

        // Write the persistor via the sole upstream writer. A concurrent
        // registration that wins the race surfaces as `WalletAlreadyExists`,
        // which is success for our purposes (the wallet IS registered).
        match self
            .inner
            .pwm
            .create_wallet_from_seed_bytes(
                self.inner.network,
                seed,
                WalletAccountCreationOptions::Default,
                birth_height_override,
            )
            .await
        {
            Ok(_pw) => {}
            Err(PlatformWalletError::WalletAlreadyExists(_)) => {
                tracing::debug!(
                    wallet = %hex::encode(seed_hash),
                    "Upstream reports wallet already exists; treating as registered"
                );
            }
            Err(e) => {
                return Err(TaskError::WalletBackend {
                    source: Arc::new(e),
                });
            }
        }

        self.resolve_registered_wallet(*seed_hash, wallet_id, &expected_account_xpub)
            .await?;
        tracing::info!(
            wallet = %hex::encode(seed_hash),
            birth_height = ?birth_height_override,
            "Registered wallet with upstream SPV backend"
        );
        Ok(())
    }

    /// Cold-boot / first-unlock reconciliation: register a wallet present in
    /// DET sidecars but absent from the upstream persistor (W2).
    ///
    /// Migrated installs, wallets created before this fix, and post-reset
    /// states land with an empty upstream persistor, so the seedless cold-boot
    /// loader has nothing to read. This re-populates the persistor the first
    /// time the seed becomes available — prompt-free for unprotected wallets at
    /// boot, on the unlock gesture for protected ones. The caller already holds
    /// the plaintext seed inside a JIT secret scope, so this introduces no new
    /// password prompt (preserves the watch-only-at-boot contract).
    ///
    /// Imported/recovered/migrated wallets may hold deposits made before
    /// registration, so this always uses `Some(0)` (genesis) — the only floor
    /// that guarantees a pre-existing deposit is found. Idempotent: a wallet
    /// already registered is a no-op.
    pub(crate) async fn ensure_upstream_registered(
        &self,
        seed_hash: &WalletSeedHash,
        seed: &[u8; 64],
    ) -> Result<(), TaskError> {
        use crate::model::wallet::birth_height::{WalletOrigin, registration_birth_height};

        if self.inner.id_map.read()?.contains_key(seed_hash) {
            return Ok(());
        }
        let flight = {
            let mut flights = self
                .inner
                .registration_flights
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            Arc::clone(
                flights
                    .entry(*seed_hash)
                    .or_insert_with(|| Arc::new(RegistrationFlight::new())),
            )
        };
        #[cfg(test)]
        let registration_test_barrier = {
            self.inner
                .registration_test_barrier
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone()
        };
        #[cfg(test)]
        if let Some(barrier) = registration_test_barrier {
            barrier.wait().await;
        }
        #[cfg(test)]
        let registration_test_pause = self
            .inner
            .registration_test_pause
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        #[cfg(test)]
        if let Some(pause) = registration_test_pause {
            pause.wait().await;
            pause.wait().await;
        }
        let outcome = flight
            .outcome
            .get_or_init(|| async {
                #[cfg(test)]
                self.inner
                    .registration_attempts
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                #[cfg(test)]
                if self
                    .inner
                    .registration_test_failure
                    .load(std::sync::atomic::Ordering::Relaxed)
                {
                    return Err(Arc::new(TaskError::WalletRegistrationXpubMismatch));
                }
                self.register_wallet_from_seed(
                    seed_hash,
                    seed,
                    registration_birth_height(WalletOrigin::Imported),
                )
                .await
                .map_err(Arc::new)
            })
            .await;

        {
            let mut flights = self
                .inner
                .registration_flights
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if flights
                .get(seed_hash)
                .is_some_and(|active| Arc::ptr_eq(active, &flight))
            {
                flights.remove(seed_hash);
            }
        }

        match outcome {
            Ok(()) => Ok(()),
            Err(source) => Err(TaskError::WalletRegistrationFlightFailed {
                source: Arc::clone(source),
            }),
        }
    }

    /// Make the registered wallet track `lock`, as if found on the chain.
    #[cfg(test)]
    pub(crate) async fn track_asset_lock_for_test(
        &self,
        seed_hash: &WalletSeedHash,
        lock: platform_wallet::wallet::asset_lock::tracked::TrackedAssetLock,
    ) {
        let wallet = self.resolve_wallet(seed_hash).await.expect("wallet");
        tokio::task::spawn_blocking(move || {
            wallet.asset_locks().recover_asset_lock_blocking(
                lock.transaction,
                lock.amount,
                lock.account_index,
                lock.funding_type,
                lock.identity_index,
                lock.out_point,
                lock.proof,
            )
        })
        .await
        .expect("track the funding transaction");
    }

    /// Give `address` on the registered wallet's Platform-payment account 0
    /// a balance of `credits`, as if a sync pass had found it.
    #[cfg(test)]
    pub(crate) async fn set_platform_address_balance_for_test(
        &self,
        seed_hash: &WalletSeedHash,
        address: dash_sdk::dpp::key_wallet::PlatformP2PKHAddress,
        credits: u64,
    ) {
        let wallet = self.resolve_wallet(seed_hash).await.expect("wallet");
        let wallet_id = wallet.wallet_id();
        let mut manager = wallet.wallet_manager().write().await;
        manager
            .get_wallet_info_mut(&wallet_id)
            .and_then(|info| {
                info.core_wallet
                    .first_platform_payment_managed_account_mut()
            })
            .expect("platform-payment account 0")
            .set_address_credit_balance(address, credits, None);
    }

    #[cfg(test)]
    pub(crate) fn registration_attempt_count(&self) -> usize {
        self.inner
            .registration_attempts
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Admission for a shielded bind or payment, held for its whole run. Waits
    /// while Clear Database runs, so an operation that started behind it finds
    /// the wallet already gone.
    pub(crate) async fn shielded_operation_admission(
        &self,
    ) -> tokio::sync::RwLockReadGuard<'_, ()> {
        #[cfg(test)]
        self.inner
            .shielded_admission_requests
            .fetch_add(1, Ordering::SeqCst);
        self.inner.shielded_lifecycle.read().await
    }

    /// Admit a password unlock without blocking the GUI thread during a clear.
    pub(crate) fn try_admit_wallet_unlock(
        &self,
    ) -> Result<tokio::sync::RwLockReadGuard<'_, ()>, TaskError> {
        self.inner
            .shielded_lifecycle
            .try_read()
            .map_err(|_| TaskError::WalletUnlockDuringClear)
    }

    /// How many shielded operation admissions were requested, granted or not.
    #[cfg(test)]
    pub(crate) fn shielded_admission_requests(&self) -> usize {
        self.inner
            .shielded_admission_requests
            .load(Ordering::SeqCst)
    }

    /// Pause the next Clear Database twice on a two-party barrier, once it
    /// excludes shielded operations and before it deletes anything.
    #[cfg(test)]
    pub(crate) fn set_clear_test_pause(&self) -> Arc<tokio::sync::Barrier> {
        let pause = Arc::new(tokio::sync::Barrier::new(2));
        *self
            .inner
            .clear_test_pause
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(Arc::clone(&pause));
        pause
    }

    #[cfg(test)]
    pub(crate) async fn clear_test_pause_point(&self) {
        let pause = self
            .inner
            .clear_test_pause
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        if let Some(pause) = pause {
            pause.wait().await;
            pause.wait().await;
        }
    }

    /// Admit Clear Database only when no wallet unlock, bootstrap, shielded
    /// bind, payment or lazy legacy secret re-wrap holds shared access. The
    /// clear never queues.
    pub(crate) fn try_exclude_shielded_operations(
        &self,
    ) -> Result<tokio::sync::RwLockWriteGuard<'_, ()>, TaskError> {
        self.inner
            .shielded_lifecycle
            .try_write()
            .map_err(|_| TaskError::WalletDataClearShieldedBusy { source: None })
    }

    /// Pause the next password unlock twice on a two-party barrier, once it
    /// holds its admission and before it verifies and saves the seed.
    #[cfg(test)]
    pub(crate) fn set_unlock_test_pause(&self) -> Arc<std::sync::Barrier> {
        let pause = Arc::new(std::sync::Barrier::new(2));
        *self
            .inner
            .unlock_test_pause
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(Arc::clone(&pause));
        pause
    }

    #[cfg(test)]
    pub(crate) fn unlock_test_pause_point(&self) {
        let pause = self
            .inner
            .unlock_test_pause
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        if let Some(pause) = pause {
            pause.wait();
            pause.wait();
        }
    }

    /// Wallet ids the upstream manager holds, including loaded wallets no DET
    /// wallet matches.
    pub(crate) async fn upstream_wallet_ids(&self) -> Vec<WalletId> {
        self.inner.pwm.wallet_ids().await
    }

    /// Pause the next shielded bind twice on a two-party barrier, once it holds
    /// its wallet handle: when it gets there, and before it binds.
    #[cfg(test)]
    pub(crate) fn set_shielded_bind_test_barrier(&self) -> Arc<tokio::sync::Barrier> {
        let barrier = Arc::new(tokio::sync::Barrier::new(2));
        *self
            .inner
            .shielded_bind_test_barrier
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(Arc::clone(&barrier));
        barrier
    }

    /// Pause the next W2 registration twice on a two-party barrier, before it
    /// publishes the wallet: when it gets there, and before it registers.
    #[cfg(test)]
    pub(crate) fn set_registration_test_pause(&self) -> Arc<tokio::sync::Barrier> {
        let pause = Arc::new(tokio::sync::Barrier::new(2));
        *self
            .inner
            .registration_test_pause
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(Arc::clone(&pause));
        pause
    }

    #[cfg(test)]
    pub(crate) fn set_registration_test_barrier(&self, parties: usize) {
        *self
            .inner
            .registration_test_barrier
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) =
            Some(Arc::new(tokio::sync::Barrier::new(parties)));
    }

    #[cfg(test)]
    pub(crate) fn set_registration_test_failure(&self, fail: bool) {
        self.inner
            .registration_test_failure
            .store(fail, std::sync::atomic::Ordering::Relaxed);
    }

    #[cfg(test)]
    pub(crate) fn set_unowned_read_test_failure(&self, fail: bool) {
        self.inner
            .unowned_read_test_failure
            .store(fail, std::sync::atomic::Ordering::Relaxed);
    }

    #[cfg(test)]
    pub(crate) fn set_swallow_next_unowned_write(&self) {
        self.inner
            .swallow_next_unowned_write
            .store(true, std::sync::atomic::Ordering::Relaxed);
    }

    #[cfg(test)]
    pub(crate) fn set_swallow_next_unowned_removal(&self) {
        self.inner
            .swallow_next_unowned_removal
            .store(true, std::sync::atomic::Ordering::Relaxed);
    }

    /// Make the next shielded clear fail with `error` in place of upstream's
    /// own result.
    #[cfg(test)]
    pub(crate) fn set_clear_shielded_test_error(&self, error: PlatformWalletError) {
        *self
            .inner
            .clear_shielded_test_error
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(error);
    }

    /// Make the shielded clear find no shielded coordinator configured.
    #[cfg(test)]
    pub(crate) fn set_clear_shielded_test_coordinator_missing(&self) {
        self.inner
            .clear_shielded_test_coordinator_missing
            .store(true, std::sync::atomic::Ordering::Relaxed);
    }

    /// Make the shielded clear return upstream's refusal for an operation in
    /// flight, as `clear_shielded` gets it while a shielded payment runs.
    #[cfg(test)]
    pub(crate) fn set_clear_shielded_test_refusal(&self, refuse: bool) {
        self.inner
            .clear_shielded_test_refusal
            .store(refuse, std::sync::atomic::Ordering::Relaxed);
    }

    #[cfg(test)]
    pub(crate) fn set_after_forget_all_test_hook(&self, hook: impl FnOnce() + Send + 'static) {
        *self
            .inner
            .after_forget_all_test_hook
            .lock()
            .expect("test hook lock") = Some(Box::new(hook));
    }

    #[cfg(test)]
    pub(crate) fn set_forget_wallet_local_state_test_failure(&self, fail: bool) {
        self.inner
            .forget_wallet_local_state_test_failure
            .store(fail, std::sync::atomic::Ordering::Relaxed);
    }

    /// Queue persister faults for the identity-funding account registration
    /// write, served one per `store` call in order.
    #[cfg(test)]
    pub(crate) fn arm_registration_persist_faults(
        &self,
        kinds: impl IntoIterator<Item = platform_wallet::changeset::PersistenceErrorKind>,
    ) {
        self.inner.persist_faults.arm(kinds);
    }

    /// `true` while an injected transient failure still holds an uncommitted
    /// account-registration changeset in the persister buffer.
    #[cfg(test)]
    pub(crate) fn registration_persist_buffer_is_staged(&self) -> bool {
        self.inner.persist_faults.has_staged_changeset()
    }

    /// Drop the staged changeset the way an unrelated writer's terminal flush
    /// does — the buffer is shared per wallet, and its loss is never reported
    /// to the account-registration caller.
    #[cfg(test)]
    pub(crate) fn discard_staged_registration_buffer(&self) {
        self.inner.persist_faults.discard_staged();
    }

    /// Arm a one-shot foreign drain of the staged buffer immediately before the
    /// `write`-th `store` on the registration path. Write 1 is the first
    /// attempt's `store`, so arming write 2 puts the drain in the backoff
    /// window between the first attempt and its retry.
    #[cfg(test)]
    pub(crate) fn discard_staged_registration_buffer_before_write(&self, write: usize) {
        self.inner.persist_faults.discard_staged_before_write(write);
    }

    /// Commit an injected pending registration before the selected retry.
    #[cfg(test)]
    pub(crate) fn commit_staged_registration_buffer_before_write(&self, write: usize) {
        self.inner.persist_faults.commit_staged_before_write(write);
    }

    /// `store` calls the identity-funding registration path has made since this
    /// backend was built — one per persist attempt.
    #[cfg(test)]
    pub(crate) fn registration_persist_store_calls(&self) -> usize {
        self.inner.persist_faults.store_calls()
    }

    /// `flush` calls the identity-funding registration path has made since this
    /// backend was built. The path makes none while
    /// [`Self::registration_persist_commits_inline`] holds: a successful
    /// `store` has already committed.
    #[cfg(test)]
    pub(crate) fn registration_persist_flush_calls(&self) -> usize {
        self.inner.persist_faults.flush_calls()
    }

    /// Whether DET's persister reports a successful `store` as already
    /// committed — the property the flush-free registration write rests on.
    #[cfg(test)]
    pub(crate) fn registration_persist_commits_inline(&self) -> bool {
        use platform_wallet::changeset::PlatformWalletPersistence;
        self.inner.wallet_persister.store_commits_inline()
    }

    /// Greatest number of identity-funding provisioning calls seen in flight at
    /// once since this backend was built.
    #[cfg(test)]
    pub(crate) fn provisioning_high_water(&self) -> usize {
        self.inner.provision_overlap.high_water()
    }

    /// `true` when a pending funding-account registration is recorded for this
    /// wallet, awaiting a rewrite by the next provisioning attempt.
    #[cfg(test)]
    pub(crate) fn has_pending_account_registrations(&self, seed_hash: &WalletSeedHash) -> bool {
        let Some(wallet_id) = self.registered_wallet_id(seed_hash) else {
            return false;
        };
        self.has_pending_account_registrations_for(wallet_id)
    }

    /// As [`Self::has_pending_account_registrations`], but keyed by the
    /// upstream id. A removed wallet is gone from `id_map`, so the seed-hash
    /// form cannot see leftovers that outlived it — which is the state worth
    /// asserting after a removal.
    #[cfg(test)]
    pub(crate) fn has_pending_account_registrations_for(&self, wallet_id: WalletId) -> bool {
        self.inner
            .buffered_account_registrations
            .lock()
            .map(|pending| pending.contains_key(&wallet_id))
            .unwrap_or(false)
    }

    /// Resolve one just-registered upstream wallet into the DET-keyed maps via
    /// the account-xpub fund-routing gate, identical in spirit to the gate the
    /// seedless loader applies per wallet.
    ///
    /// Fund-routing gate (HIGH): the registered wallet's BIP44 account xpub
    /// MUST equal `expected_account_xpub` — DET's published xpub for this
    /// seed. A mismatch means the upstream wallet would route funds for a
    /// different seed than DET believes it holds, so it is rejected (never
    /// inserted into the maps, never displayed) rather than silently trusted.
    async fn resolve_registered_wallet(
        &self,
        seed_hash: WalletSeedHash,
        wallet_id: WalletId,
        expected_account_xpub: &[u8],
    ) -> Result<(), TaskError> {
        // A concurrent registration that won the create race may sit between
        // inserting the wallet upstream and exposing it through `get_wallet`, so
        // a single probe can read `None` even though the wallet IS being
        // registered. Re-poll a few times before declaring it missing — this is
        // the TOCTOU tolerance for the A→B window the loser can land in
        // (CWE-362/367). The fund-routing xpub gate below is unchanged.
        let mut pw = None;
        for attempt in 0..REGISTRATION_RESOLVE_RETRIES {
            if let Some(found) = self.inner.pwm.get_wallet(&wallet_id).await {
                pw = Some(found);
                break;
            }
            if attempt + 1 < REGISTRATION_RESOLVE_RETRIES {
                tokio::time::sleep(REGISTRATION_RESOLVE_BACKOFF).await;
            }
        }
        let Some(pw) = pw else {
            return Err(TaskError::WalletBackend {
                source: Arc::new(platform_wallet::error::PlatformWalletError::WalletNotFound(
                    hex::encode(wallet_id),
                )),
            });
        };

        let registered_xpub = self.bip44_account_xpub_encoded(&pw).await;
        if registered_xpub.as_deref() != Some(expected_account_xpub) {
            tracing::warn!(
                wallet = %hex::encode(seed_hash),
                "Registered wallet xpub does not match DET's published xpub; rejecting (fund-routing gate)"
            );
            return Err(TaskError::WalletRegistrationXpubMismatch);
        }

        self.inner.id_map.write()?.insert(seed_hash, wallet_id);
        self.inner
            .wallets
            .write()?
            .insert(wallet_id, Arc::clone(&pw));
        self.inner
            .snapshots
            .register_wallet(seed_hash, wallet_id, pw);
        self.hydrate_persisted_transactions_nonfatal(&wallet_id);
        self.inner.snapshots.recompute(&wallet_id);
        Ok(())
    }

    fn hydrate_persisted_transactions_nonfatal(&self, wallet_id: &WalletId) {
        match self.hydrate_persisted_transactions(wallet_id) {
            Ok(outcome) => {
                let status = if outcome.skipped_rows == 0 {
                    TransactionHistoryStatus::Complete
                } else {
                    let error = Arc::new(TaskError::WalletTransactionHistoryPartial {
                        source: WalletTransactionHistoryError::RowsSkipped {
                            skipped_rows: outcome.skipped_rows,
                        },
                    });
                    TransactionHistoryStatus::Partial {
                        skipped_rows: outcome.skipped_rows,
                        error,
                    }
                };
                self.inner
                    .snapshots
                    .set_transaction_history_status(*wallet_id, status);
                tracing::debug!(
                    wallet_id = %hex::encode(wallet_id),
                    hydrated_rows = outcome.hydrated_rows,
                    skipped_rows = outcome.skipped_rows,
                    "Persisted transaction history hydration complete"
                );
            }
            Err(error) => {
                tracing::warn!(
                    wallet_id = %hex::encode(wallet_id),
                    error = ?error,
                    "Persisted transaction history could not be loaded; continuing wallet registration"
                );
                self.inner.snapshots.set_transaction_history_status(
                    *wallet_id,
                    TransactionHistoryStatus::Unavailable {
                        error: Arc::new(error),
                    },
                );
            }
        }
    }

    /// Restore persisted public transaction records before publishing a
    /// wallet's first display snapshot. This path never touches wallet secrets.
    fn hydrate_persisted_transactions(
        &self,
        wallet_id: &WalletId,
    ) -> Result<PersistedTransactionHydration, TaskError> {
        use crate::backend_task::error::WalletTransactionHistoryError;
        use platform_wallet::changeset::PlatformWalletPersistence;
        use platform_wallet_storage::WalletStorageError;

        let storage_error = |source: rusqlite::Error| TaskError::WalletTransactionHistoryLoad {
            source: WalletTransactionHistoryError::Persistence {
                source: WalletStorageError::Sqlite(source).into(),
            },
        };
        let connection = rusqlite::Connection::open_with_flags(
            &self.inner.wallet_database_path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .map_err(storage_error)?;
        let mut skipped_rows = 0;
        let mut skipped_contexts = Vec::new();
        let txid_bytes = {
            // Upstream's public API decodes full records one txid at a time.
            // Enumerate only its keys here, then delegate every record read.
            // Project invalid widths to an empty blob before materialization;
            // `Txid::from_slice` below then returns the typed hash error.
            let mut statement = connection
                .prepare(
                    "SELECT CASE WHEN length(txid) = 32 THEN txid ELSE X'' END \
                     FROM core_transactions WHERE wallet_id = ?1 ORDER BY txid",
                )
                .map_err(storage_error)?;
            let rows = statement
                .query_map([wallet_id.as_slice()], |row| row.get::<_, Vec<u8>>(0))
                .map_err(storage_error)?;
            let mut txid_bytes = Vec::new();
            for (row_index, row) in rows.enumerate() {
                match row {
                    Ok(bytes) => txid_bytes.push(bytes),
                    Err(source) => {
                        record_persisted_transaction_skip(
                            &mut skipped_rows,
                            &mut skipped_contexts,
                            || format!("row {row_index} read failed: {source:?}"),
                        );
                    }
                }
            }
            txid_bytes
        };
        drop(connection);

        let mut records = Vec::with_capacity(txid_bytes.len());
        for bytes in txid_bytes {
            let txid = match dash_sdk::dpp::dashcore::Txid::from_slice(&bytes) {
                Ok(txid) => txid,
                Err(source) => {
                    record_persisted_transaction_skip(
                        &mut skipped_rows,
                        &mut skipped_contexts,
                        || format!("invalid transaction id length {}: {source:?}", bytes.len()),
                    );
                    continue;
                }
            };
            match self
                .inner
                .wallet_persister
                .get_core_tx_record(*wallet_id, &txid)
            {
                Ok(Some(record)) => records.push(record),
                Ok(None) => {
                    record_persisted_transaction_skip(
                        &mut skipped_rows,
                        &mut skipped_contexts,
                        || format!("record disappeared for transaction id {txid}"),
                    );
                }
                Err(source) => {
                    record_persisted_transaction_skip(
                        &mut skipped_rows,
                        &mut skipped_contexts,
                        || format!("record read failed for transaction id {txid}: {source:?}"),
                    );
                }
            }
        }

        let hydrated_rows = records.len();
        self.inner
            .snapshots
            .hydrate_transactions(wallet_id, records.iter());
        if skipped_rows > 0 {
            tracing::warn!(
                wallet_id = %hex::encode(wallet_id),
                skipped_rows,
                sampled_contexts = ?skipped_contexts,
                "Persisted transaction history loaded with skipped rows"
            );
        }
        Ok(PersistedTransactionHydration {
            hydrated_rows,
            skipped_rows,
        })
    }

    /// Wipe every piece of DET-local state for a forgotten wallet — the
    /// encrypted seed-envelope vault, the session secret cache, the wallet-meta
    /// sidecar, and the in-memory `id_map`/`wallets`/snapshot registration.
    /// (Orchard state lives in the upstream coordinator now and is detached by
    /// [`Self::remove_upstream_wallet`].)
    ///
    /// This is the synchronous secret-bearing cleanup. The upstream
    /// (watch-only, seedless) persistor removal is the sole async step and is
    /// driven separately via [`Self::remove_upstream_wallet`]. Persisted secret
    /// state is removed before the in-memory handle, so a mid-failure crash
    /// never leaves a recoverable seed behind a forgotten in-memory entry.
    /// Resilient to partial failure: each step is logged and the rest still
    /// run. Idempotent — forgetting an unknown wallet is a no-op success. If any
    /// delete fails, the first failure is returned so the caller never reports a
    /// clean wipe when a recoverable secret may survive on disk.
    pub(crate) fn forget_wallet_local_state(
        &self,
        seed_hash: &WalletSeedHash,
        wallet_id: Option<WalletId>,
    ) -> Result<(), TaskError> {
        #[cfg(test)]
        if self
            .inner
            .forget_wallet_local_state_test_failure
            .load(std::sync::atomic::Ordering::Relaxed)
        {
            return Err(TaskError::WalletDataClearUnavailable);
        }

        let mut first_error: Option<TaskError> = None;

        // Seed vault — delete BOTH the raw `seed.raw.v1` (the current form) and
        // the legacy `envelope.v1`. Idempotent on both; a wallet may be in
        // either form (raw post-migration, legacy pre-migration), so removal
        // must clear whichever is present to leave no recoverable seed.
        if let Err(e) = self.wallet_seeds().delete_raw(seed_hash) {
            tracing::warn!(
                wallet = %hex::encode(seed_hash),
                error = ?e,
                "Failed to delete raw seed from vault"
            );
            first_error.get_or_insert(e);
        }
        if let Err(e) = self.wallet_seeds().delete(seed_hash) {
            tracing::warn!(
                wallet = %hex::encode(seed_hash),
                error = ?e,
                "Failed to delete seed envelope from vault"
            );
            first_error.get_or_insert(e);
        }

        // Session secret cache (any remembered plaintext seed).
        self.inner.secret_access.forget(&Self::hd_scope(seed_hash));

        // DET wallet-meta sidecar.
        if let Err(e) = self.wallet_meta().delete(self.inner.network, seed_hash) {
            tracing::warn!(
                wallet = %hex::encode(seed_hash),
                error = ?e,
                "Failed to delete wallet-meta sidecar"
            );
            first_error.get_or_insert(e);
        }

        // DET auth-pubkey cache. The wallet-scope cascade removes it only with
        // the upstream wallet row; deleting it here, under the cache's write
        // lock, also stops a warm still in flight from writing it back.
        if let Err(e) = self
            .auth_pubkey_cache()
            .delete(self.inner.network, seed_hash)
        {
            tracing::warn!(
                wallet = %hex::encode(seed_hash),
                error = ?e,
                "Failed to delete auth-pubkey cache"
            );
            first_error.get_or_insert(e);
        }

        // Plaintext Orchard state (notes + nullifier cursor) now lives in the
        // upstream coordinator store; `remove_upstream_wallet` detaches it.

        // DET-side avatar cache. Avatars live in the cross-network
        // Global scope keyed by URL, not partitioned per wallet, so a forgotten
        // wallet's contact avatars would otherwise survive deletion forever.
        // It is a rebuild-on-view cache, so clearing the whole thing on any
        // wallet removal is correct and cheap.
        if let Err(e) = self.avatar_cache().clear() {
            tracing::warn!(
                wallet = %hex::encode(seed_hash),
                error = ?e,
                "Failed to clear avatar cache during wallet removal"
            );
            first_error.get_or_insert(e);
        }

        // In-memory maps + snapshot registration.
        if let Some(wallet_id) = wallet_id {
            self.inner.id_map.write()?.remove(seed_hash);
            // This guard MUST stay a statement temporary, dropped at the
            // semicolon. `mark_account_registrations_staged` takes the locks
            // the other way round (pending set, then a `wallets` read), so
            // holding this one across the prune below — e.g. by binding it to
            // a `let` that outlives this line — closes the cycle and hangs
            // wallet removal against a concurrent provisioning.
            self.inner.wallets.write()?.remove(&wallet_id);
            self.inner.snapshots.forget_wallet(seed_hash, &wallet_id);
            // A same-seed re-import computes the same `WalletId`, so a pending
            // registration left behind here would be inherited by the fresh
            // wallet and rewritten against accounts it never provisioned.
            //
            // Order matters: `wallets` is cleared above BEFORE this prune, and
            // `mark_account_registrations_staged` checks `wallets` while
            // holding this same lock. That pairing is what stops a
            // provisioning call still inside its retry window from recording a
            // marker that outlives the wallet — this path is synchronous and
            // cannot take the wallet's async provisioning lock.
            self.inner
                .buffered_account_registrations
                .lock()?
                .remove(&wallet_id);
        }

        match first_error {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }

    /// The upstream `WalletId` DET has registered for `seed_hash`, if any.
    /// Sync, lock-free-ish (one read lock). Used by the sync wallet-removal
    /// path to drive the async upstream persistor removal off the main thread.
    pub(crate) fn registered_wallet_id(&self, seed_hash: &WalletSeedHash) -> Option<WalletId> {
        self.inner.id_map.read().ok()?.get(seed_hash).copied()
    }

    /// Reset the upstream shielded coordinator for this network: quiesces the
    /// 60-second sync loop and empties the coordinator's per-subwallet store so
    /// the next bind cold-resyncs from index 0. Used by the "delete all local
    /// data" sweep, which must keep its own data when this fails.
    pub(crate) async fn clear_shielded(&self, data_dir: &Path) -> Result<(), TaskError> {
        let path = shielded_database_path(data_dir, self.inner.network);
        let path = std::path::absolute(&path).unwrap_or(path);
        // Upstream reports a missing coordinator as a store error, like a
        // failed reset; asked first, it is known to have cleared nothing.
        let coordinator_missing = self.inner.pwm.shielded_coordinator().await.is_none();
        #[cfg(test)]
        let coordinator_missing = coordinator_missing
            || self
                .inner
                .clear_shielded_test_coordinator_missing
                .load(std::sync::atomic::Ordering::Relaxed);
        if coordinator_missing {
            return Err(TaskError::WalletDataClearShieldedUnavailable { path });
        }
        let map_error = |error| shielded_clear_error(error, path);
        #[cfg(test)]
        if let Some(error) = self
            .inner
            .clear_shielded_test_error
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take()
        {
            return Err(map_error(error));
        }
        #[cfg(test)]
        if self
            .inner
            .clear_shielded_test_refusal
            .load(std::sync::atomic::Ordering::Relaxed)
        {
            return Err(map_error(PlatformWalletError::ShieldedOperationInProgress));
        }

        self.inner.pwm.clear_shielded().await.map_err(map_error)
    }

    /// Remove a wallet from the upstream `det-<network>.sqlite` persistor
    /// (also detaches the shielded coordinator). The watch-only persistor row
    /// carries no seed, so this is safe to drive asynchronously after the sync
    /// secret-bearing cleanup has already run. A `WalletNotFound` race is
    /// success.
    pub(crate) async fn remove_upstream_wallet(
        &self,
        wallet_id: &WalletId,
    ) -> Result<(), TaskError> {
        use platform_wallet::error::PlatformWalletError;
        use platform_wallet_storage::WalletStorageError;

        match self.inner.pwm.remove_wallet(wallet_id).await {
            Ok(_) | Err(PlatformWalletError::WalletNotFound(_)) => {}
            Err(source) => {
                return Err(TaskError::WalletBackend {
                    source: Arc::new(source),
                });
            }
        }

        match self
            .inner
            .wallet_persister
            .delete_wallet_skip_backup(*wallet_id)
        {
            Ok(_) | Err(WalletStorageError::WalletNotFound { .. }) => Ok(()),
            Err(source) => Err(TaskError::WalletStorage {
                source: source.into(),
            }),
        }
    }

    /// Permanently wipe the DET-local state of EVERY wallet on this network —
    /// the "delete all local data" sweep (F60). Enumerates every persisted HD
    /// wallet (the wallet-meta sidecar) and every imported single key (the
    /// single-key sidecar), so it reaches wallets that were never loaded into
    /// memory this session, not just the in-memory set.
    ///
    /// Synchronous: it wipes the secret-bearing state (seed-envelope vault,
    /// single-key vault, sidecars, shielded notes, session cache, in-memory
    /// maps) with no runtime. Returns a [`ClearAllOutcome`] carrying the
    /// upstream `WalletId`s whose watch-only persistor rows still need the async
    /// [`Self::remove_upstream_wallet`] removal — the caller drives those
    /// off-thread — plus every delete failure. Resilient to partial failure:
    /// every wallet is attempted even after one fails.
    pub(crate) fn forget_all_wallets_local(&self) -> ClearAllOutcome {
        self.inner.profile_timestamps.clear();
        let network = self.inner.network;

        // HD wallets: enumerate from the persisted wallet-meta sidecar so a
        // never-loaded wallet is still wiped.
        let mut upstream_ids = Vec::new();
        let mut hd_seed_hashes = Vec::new();
        let mut failures: Vec<TaskError> = Vec::new();
        for (seed_hash, _meta) in self.wallet_meta().list(network) {
            hd_seed_hashes.push(seed_hash);
            let wallet_id = self.registered_wallet_id(&seed_hash);
            if let Some(id) = wallet_id {
                upstream_ids.push(id);
            }
            // `forget_wallet_local_state` logs each failed step; keep only the
            // returned first failure so the caller can report a partial wipe.
            if let Err(e) = self.forget_wallet_local_state(&seed_hash, wallet_id) {
                failures.push(e);
            }
        }

        // Single-key wallets: enumerate from the persisted single-key sidecar
        // and forget each (vault row + sidecar meta + index entry).
        let single_key = self.single_key();
        for key in single_key.list_persisted() {
            if let Err(e) = single_key.forget(&key.address) {
                tracing::warn!(
                    address = %key.address,
                    error = ?e,
                    "Failed to forget single-key wallet during clear-all"
                );
                failures.push(e);
            }
        }

        // Belt-and-suspenders: drop any remaining session-cached secrets
        // (single-key forget does not clear the session cache).
        self.forget_all_secrets();

        #[cfg(test)]
        if let Some(hook) = self
            .inner
            .after_forget_all_test_hook
            .lock()
            .expect("test hook lock")
            .take()
        {
            hook();
        }

        ClearAllOutcome {
            upstream_ids,
            hd_seed_hashes,
            failures,
        }
    }

    /// Delete the auth-pubkey cache of every wallet in `seed_hashes`, returning
    /// each failure. Call only once the wallets left the loaded
    /// [`WalletContext`](wallet_context::WalletContext): from then on a warm
    /// still in flight cannot write an entry back, so this deletion is final.
    pub(crate) fn forget_auth_pubkey_caches(
        &self,
        seed_hashes: &[WalletSeedHash],
    ) -> Vec<TaskError> {
        let cache = self.auth_pubkey_cache();
        seed_hashes
            .iter()
            .filter_map(|seed_hash| {
                cache
                    .delete(self.inner.network, seed_hash)
                    .inspect_err(|error| {
                        tracing::warn!(
                            wallet = %hex::encode(seed_hash),
                            ?error,
                            "Failed to delete auth-pubkey cache after unloading wallets"
                        );
                    })
                    .err()
            })
            .collect()
    }

    /// Start chain sync and the periodic upstream coordinators.
    ///
    /// Upstream has no single `PlatformWalletManager::start()`; this
    /// orchestrates the parts: `SpvRuntime::start(ClientConfig)` followed by
    /// `spawn_run_loop()`, plus the platform-address / identity / shielded sync
    /// coordinators.
    ///
    /// `SpvRuntime::start()` initializes the network manager, disk storage,
    /// and SPV client. The sync loop runs separately on the tokio runtime;
    /// later sync failures surface asynchronously through the upstream run
    /// task and the `EventBridge` `on_error` callback.
    ///
    /// Idempotent: concurrent calls join one shared-result flight, and calls
    /// after a successful start reuse its `Ok(())` without spawning a second
    /// run loop.
    ///
    /// SPV is spawned immediately, but the Platform/identity sync coordinators
    /// are gated on masternode-list readiness via [`CoordinatorGate`]: starting
    /// them before quorums exist fires proof-verifying DAPI calls that fail
    /// locally and get every node banned by the SDK. The gate fires them once,
    /// either now (if masternodes already synced) or when the `EventBridge`
    /// reports the masternode list reached `Synced`.
    pub async fn start(&self) -> Result<(), TaskError> {
        self.start_while(|| true).await.map(|_| ())
    }

    /// [`Self::start`] for a start that a later disconnect can overrule.
    ///
    /// `still_wanted` is read under the lock [`Self::stop_in_place`] holds, so
    /// a start that sees `true` is always stopped by a stop requested after
    /// it. It is read again when a stop got there first: an overruled start
    /// stands down, where an unconditional one retries on the re-armed latch.
    ///
    /// Returns whether chain sync is started; `Ok(false)` means this call
    /// stood down without starting it.
    pub async fn start_while(
        &self,
        still_wanted: impl Fn() -> bool + Send + Sync,
    ) -> Result<bool, TaskError> {
        loop {
            let flight = self.inner.start_latch.flight();
            let outcome = flight
                .outcome
                .get_or_init(|| async {
                    let Some(_lifecycle) = self.inner.start_latch.claim(&flight).await else {
                        return Err(StartFlightError::Superseded);
                    };
                    if !still_wanted() {
                        // A caller that joined this flight may still be wanted:
                        // leave it a fresh one to decide on.
                        self.inner.start_latch.reset_if_current(&flight);
                        return Err(StartFlightError::Superseded);
                    }
                    flight.begun.store(true, Ordering::SeqCst);
                    match self.start_once().await {
                        Ok(()) => Ok(()),
                        Err(source) => {
                            self.inner.start_latch.reset_if_current(&flight);
                            Err(StartFlightError::Failed(Arc::new(redact_wallet_error(
                                source,
                            ))))
                        }
                    }
                })
                .await;

            match outcome {
                Ok(()) => return Ok(true),
                Err(StartFlightError::Failed(source)) => {
                    return Err(TaskError::WalletBackend {
                        source: Arc::clone(source),
                    });
                }
                Err(StartFlightError::Superseded) if !still_wanted() => return Ok(false),
                Err(StartFlightError::Superseded) => {}
            }
        }
    }

    #[expect(
        clippy::result_large_err,
        reason = "PlatformWalletError is an upstream type we cannot shrink"
    )]
    async fn start_once(&self) -> Result<(), PlatformWalletError> {
        self.inner.protocol_refresh.stop().await;
        let config = self.build_client_config();

        // New API: `start(config)` (async, initializes the SPV client) is called first,
        // then `spawn_run_loop()` (sync, spawns the background run-loop task).
        // The old `spawn_in_background(config)` combined both steps.
        let spv = self.inner.pwm.spv_arc();
        spv.start(config).await?;
        self.inner.protocol_refresh.start(
            self.inner.app_context.clone(),
            Arc::clone(&self.inner.coordinator_gate),
        );
        spv.spawn_run_loop();

        // Defer the coordinator starts behind the quorum-readiness gate. The
        // gate is reachable from the `EventBridge`, which the long-lived SPV
        // run loop holds, so the action captures WEAK handles: a strong capture
        // would pin the coordinators (and through them the persister's advisory
        // lock) for as long as the SPV task lives, surviving backend teardown
        // and blocking the next reconnect's persister open. At fire time the
        // backend is live, so the upgrade always succeeds.
        let platform_address_sync = Arc::downgrade(&self.inner.pwm.platform_address_sync_arc());
        let identity_sync = Arc::downgrade(&self.inner.pwm.identity_sync_arc());
        // Shielded sync coordinator (Orchard note scanning). Runs the
        // background `ShieldedSyncManager` loop once masternodes are ready.
        // `configure_shielded` (called in `new()`) opens the coordinator's
        // SQLite file up front; `start()` here just fires the scan loop.
        // If no wallets have called `bind_shielded` yet, each pass produces
        // an empty summary and returns immediately — safe no-op.
        let shielded_sync = Arc::downgrade(&self.inner.pwm.shielded_sync_arc());
        // Owned clone of the frame-loop sender: the gate closure fires exactly
        // once per session (single-winner `fired`), so this nudges `AppState` to
        // run the all-wallets identity sweep at most once, right when Platform
        // is provably reachable.
        let task_result_sender = self.inner.task_result_sender.clone();
        let network = self.inner.network;
        let refresh_protocol = protocol_refresh_action(self.inner.app_context.clone());
        self.inner.coordinator_gate.arm(Box::new(move || {
            refresh_protocol();
            match platform_address_sync.upgrade() {
                Some(coordinator) => coordinator.start(),
                None => tracing::warn!(
                    coordinator = "platform-address-sync",
                    "Coordinator start skipped: backend torn down before the quorum gate fired"
                ),
            }
            match identity_sync.upgrade() {
                Some(coordinator) => coordinator.start(),
                None => tracing::warn!(
                    coordinator = "identity-sync",
                    "Coordinator start skipped: backend torn down before the quorum gate fired"
                ),
            }
            match shielded_sync.upgrade() {
                Some(coordinator) => coordinator.start(),
                None => tracing::warn!(
                    coordinator = "shielded-sync",
                    "Coordinator start skipped: backend torn down before the quorum gate fired"
                ),
            }
            // Platform is reachable now — ask the frame loop to start the
            // all-wallets identity discovery sweep. Non-blocking and fired once
            // (single-winner gate): a full 256-deep channel would drop this and
            // the sweep would not run until a reconnect re-arms the gate, but the
            // user can always run discovery manually, so the drop is tolerated.
            let _ = task_result_sender.try_send(TaskResult::wallet_event(
                network,
                BackendTaskSuccessResult::PlatformReadyDiscoverIdentities,
            ));
        }));

        Ok(())
    }

    /// Whether this backend's SPV session has the masternode list needed for proofs.
    pub(crate) fn quorum_keys_ready(&self) -> bool {
        self.inner.coordinator_gate.masternodes_ready()
    }

    /// Report the masternode list synced, as the SPV event bridge does.
    #[cfg(test)]
    pub(crate) fn mark_quorum_keys_ready_for_test(&self) {
        self.inner.coordinator_gate.on_masternodes_ready();
    }

    /// Schedule a metadata probe within the running, quorum-ready SPV session.
    pub(crate) fn queue_platform_protocol_refresh(&self) {
        self.inner.protocol_refresh.queue();
    }

    /// Whether chain sync has been started on this backend.
    ///
    /// Reflects the latch set by [`Self::start`]; used by tests and by callers
    /// that want to avoid a redundant spawn attempt.
    pub fn is_started(&self) -> bool {
        self.inner.start_latch.is_started()
    }

    /// Stop all upstream background tasks. Idempotent.
    ///
    /// Drains metadata probes, stops the SPV run-loop task, then quiesces the
    /// sync-manager coordinators. Ordering matters for the platform-open registry:
    ///
    /// The spawned SPV background task holds `Arc<SpvRuntime>`, which
    /// transitively keeps `Arc<SqlitePersister>` alive via the chain
    /// `SpvRuntime → event_manager → DashPayPaymentHandler → persister`.  The upstream
    /// `platform-wallet-storage` crate uses a process-global `REGISTRY`
    /// (`OnceLock<Mutex<HashSet<PathBuf>>>`) to enforce a single open per
    /// path; a path is removed from the registry only in
    /// `Drop<SqlitePersister>`.  A still-running SPV task prevents the last
    /// `Arc<SqlitePersister>` from dropping, so the path stays registered and
    /// the next `WalletBackend::new` (reconnect) fails with
    /// `WalletStorageError::AlreadyOpen`.
    ///
    /// Calling `SpvRuntime::stop()` here joins the background task
    /// (abort-with-15 s timeout), releasing those transitive refs.  Once the
    /// task is gone, the remaining refs are all structural (inside
    /// `PlatformWalletManager`) and are released synchronously when the
    /// `WalletBackend` itself is dropped by the caller.
    ///
    /// Coordinator ordering: stopping the SPV *producer* before the
    /// *consumers* is safe — no new events can arrive, and any in-flight
    /// `sync_now` pass will complete before the subsequent `quiesce()` returns.
    pub async fn shutdown(&self) {
        let _lifecycle = self.inner.start_latch.lifecycle.lock().await;
        self.inner.coordinator_gate.disarm();
        self.inner.token_sync_admission.seal();
        self.inner.protocol_refresh.stop().await;
        // Stop the SPV run-loop first: joins/aborts the background task so the
        // transitive Arc<SqlitePersister> it holds is released before the
        // manager tears down its coordinators.  Errors here are non-fatal —
        // teardown must proceed regardless.
        if let Err(e) = self.inner.pwm.spv().stop().await {
            tracing::warn!(
                error = ?redact_wallet_error(e),
                "SPV run loop did not stop cleanly during shutdown; continuing teardown"
            );
        }
        // `pwm.shutdown()` quiesces the periodic coordinators — draining any
        // in-flight pass and its persister / host-callback fan-out — then drains
        // the wallet-event adapter task. Best-effort: a non-clean report flags a
        // still-live worker or orphan, which teardown proceeds past regardless —
        // log it rather than surface it.
        warn_if_shutdown_unclean(&self.inner.pwm.shutdown().await);
    }

    /// Stop chain sync **in place**, keeping this backend (and its
    /// `Arc<SqlitePersister>`) alive so a same-network reconnect can restart
    /// on the SAME instance via [`Self::start`] — the persister DB is never
    /// closed/reopened, so the reconnect cannot hit
    /// `WalletStorageError::AlreadyOpen` (the root of the B-2 bug) by
    /// construction.
    ///
    /// Unlike [`Self::shutdown`], this deliberately does **not** call
    /// `pwm.shutdown()`: that cancels and joins the wallet-event adapter task,
    /// which has no re-create path, so a subsequent restart would lose event
    /// processing. Metadata probes are cancelled and drained before the SPV
    /// session loses its quorum keys. The restartable pieces stop in order:
    ///
    /// 1. `pwm.spv().stop()` — stops/joins the SPV run loop (releasing the SPV
    ///    storage advisory lock) while leaving the `SpvRuntime` and its
    ///    `PlatformEventManager` in place for the next `spawn_in_background`.
    /// 2. `quiesce()` the three sync coordinators (cancel + drain the in-flight
    ///    pass) via their `Arc` accessors — NOT `pwm.shutdown()` — so the event
    ///    adapter keeps running.
    /// 3. Re-arm the DET start gates ([`StartLatch::reset`] +
    ///    [`CoordinatorGate::reset`]) so the reconnect's `start()` spawns the
    ///    run loop again and re-fires the coordinators once masternodes re-sync.
    ///
    /// SPV is stopped before the coordinators (producer before consumers),
    /// mirroring [`Self::shutdown`]'s ordering.
    ///
    /// This is the live same-network disconnect path
    /// ([`AppContext::stop_spv`](crate::context::AppContext::stop_spv) calls it).
    ///
    /// SAFETY (restart-in-place vs the upstream coordinators): restarting the
    /// SAME coordinator instance is race-free because every coordinator clears
    /// its cancel slot under a `background_generation` guard in the pinned
    /// platform rev — `identity_sync`, `shielded_sync`, and (since b4506492)
    /// `platform_address_sync`. Without that guard a lagging old thread could
    /// clobber a freshly-installed cancel token, leaking an uncancellable /
    /// duplicate loop; the guard makes the stale thread observe the bumped
    /// generation and stand down.
    pub async fn stop_in_place(&self) {
        let _lifecycle = self.inner.start_latch.lifecycle.lock().await;
        self.inner.coordinator_gate.disarm();
        self.inner.token_sync_admission.close();
        self.inner.protocol_refresh.stop().await;
        // 1. Stop the SPV run loop first (producer), keeping the SpvRuntime.
        if let Err(e) = self.inner.pwm.spv().stop().await {
            tracing::warn!(
                error = ?redact_wallet_error(e),
                "SPV run loop did not stop cleanly during stop_in_place; continuing"
            );
        }
        // 2. Quiesce the coordinators (consumers) directly — do NOT call
        //    `pwm.shutdown()`, which would also tear down the non-restartable
        //    wallet-event adapter.
        //    A coordinator that does not drain within its budget leaves its
        //    upstream quiescing gate closed, so the reconnect cannot restart
        //    it — name the one that wedged instead of reconnecting silently.
        if !self.inner.pwm.platform_address_sync_arc().quiesce().await {
            tracing::warn!(
                "Platform address sync did not drain during disconnect; it stays inactive until a later stop drains it"
            );
        }
        let identity_sync_drained = self.inner.pwm.identity_sync_arc().quiesce().await;
        if !identity_sync_drained {
            tracing::warn!(
                "Identity sync did not drain during disconnect; it stays inactive until a later stop drains it"
            );
        }
        if !self.inner.pwm.shielded_sync_arc().quiesce().await {
            tracing::warn!(
                "Shielded sync did not drain during disconnect; it stays inactive until a later stop drains it"
            );
        }
        // 3. Re-arm the DET start gates for the next start() on this backend.
        self.inner.start_latch.reset();
        self.inner.coordinator_gate.reset();
        // Reopen only now, so a refresh admitted from here on sees this
        // backend as not started rather than reading mid-disconnect. A slow
        // pass reopens it on the first read after it drains.
        if identity_sync_drained {
            self.inner.token_sync_admission.reopen();
        } else {
            self.inner.token_sync_admission.defer_reopen();
        }
    }

    /// Whether this backend's own sync session takes a token balance read now:
    /// no stop has closed token sync and its masternode list has synced. The
    /// shared connection status can still report a previous session.
    pub(crate) fn admit_token_balance_read(&self) -> Result<(), TokenBalanceSyncError> {
        // No start or stop is running while the lifecycle lock is free.
        if let Ok(_lifecycle) = self.inner.start_latch.lifecycle.try_lock() {
            let drained = !self.inner.pwm.identity_sync().is_syncing();
            self.inner.token_sync_admission.reopen_if_deferred(drained);
        }
        if self.inner.token_sync_admission.current() & 1 == 1 {
            Err(TokenBalanceSyncError::SyncStopped)
        } else if !self.inner.coordinator_gate.masternodes_ready() {
            Err(if self.is_started() {
                TokenBalanceSyncError::MasternodesNotReady
            } else {
                TokenBalanceSyncError::SyncStopped
            })
        } else {
            Ok(())
        }
    }

    /// Mark chain sync as started, as [`Self::start`] does.
    #[cfg(test)]
    pub(crate) fn mark_started_for_test(&self) {
        self.inner
            .start_latch
            .flight()
            .begun
            .store(true, Ordering::SeqCst);
    }

    /// Hold starts and stops pending, so tests can join multiple callers to
    /// one flight or pin a stop on its way.
    #[cfg(any(test, feature = "testing"))]
    pub async fn lock_start_lifecycle_for_test(&self) -> tokio::sync::MutexGuard<'_, ()> {
        self.inner.start_latch.lifecycle.lock().await
    }

    /// Number of wallets currently registered with the backend.
    #[cfg(test)]
    pub async fn wallet_count(&self) -> usize {
        self.inner.pwm.wallet_ids().await.len()
    }

    /// Typed key/value adapter backed by the same upstream persister as
    /// wallet state. Used for DET-owned application data (settings,
    /// scheduled votes, DashPay overlays, etc.) that has no upstream
    /// schema of its own. See [`DetKv`] for namespacing conventions and
    /// the schema-version envelope.
    pub fn kv(&self) -> DetKv {
        DetKv::new(Arc::clone(&self.inner.wallet_persister))
    }

    /// Persisted platform-address warm-start data, read straight from the
    /// persister so the per-address tab, total balance, and "Addresses synced"
    /// label can render the last-synced snapshot on cold boot —
    /// network-independent, before the coordinator's first (network) pass.
    ///
    /// Per wallet: owned [`PlatformAddressEntry`] values (each carrying its
    /// DIP-17 `account`/`index` recovered from the persisted provider state)
    /// plus the persisted `(timestamp, height)` cursor when a prior sync
    /// completed. One full persister read; on failure returns empty and the
    /// first coordinator push warms the UI once the network is reachable.
    pub(crate) fn persisted_platform_address_warm_start(&self) -> PlatformWarmStartSeed {
        use platform_wallet::changeset::PlatformWalletPersistence;
        let start = match self.inner.wallet_persister.load() {
            Ok(start) => start,
            Err(e) => {
                tracing::debug!(error = ?e, "platform-address warm-start: persister load failed");
                return Vec::new();
            }
        };
        let per_wallet: Vec<(WalletId, Vec<PlatformAddressEntry>, u64, u64)> = start
            .platform_addresses
            .into_iter()
            .map(|(wallet_id, state)| {
                let entries: Vec<PlatformAddressEntry> = state
                    .per_account
                    .iter()
                    .flat_map(|(&account, account_state)| {
                        account_state.found().iter().map(move |(p2pkh, funds)| {
                            PlatformAddressEntry {
                                hash: p2pkh.to_bytes(),
                                balance: funds.balance,
                                nonce: funds.nonce,
                                account,
                                // Recover the DIP-17 index from the account's
                                // index↔address bijection so the address is
                                // registered exactly on warm-start; `None` (a
                                // found address absent from the bimap should not
                                // happen) falls back to reverse-derivation.
                                index: account_state.addresses().get_by_right(p2pkh).copied(),
                            }
                        })
                    })
                    .collect();
                (wallet_id, entries, state.sync_timestamp, state.sync_height)
            })
            .collect();
        platform_warm_start_seed(per_wallet, |wallet_id| {
            self.inner.snapshots.seed_hash_for(wallet_id)
        })
    }

    /// Per-`(identity, token)` balance view (T6 seam). Reads the lock-free
    /// snapshot published after a requested sync pass off the
    /// upstream `IdentitySyncManager`. Infallible, frame-safe. See
    /// [`token_balance`] for the syncing-vs-zero contract.
    pub fn token_balances(&self) -> UpstreamTokenBalances {
        UpstreamTokenBalances::new(&self.inner.token_balances)
    }

    /// Reflect a proof-derived post-transaction balance in the token-balance
    /// snapshot immediately, before the next upstream sync pass confirms it.
    /// Synchronous and lock-free. Used by token mutation tasks (mint /
    /// transfer / burn / purchase / claim) for instant UI feedback.
    pub fn apply_known_token_balance(
        &self,
        identity_id: dash_sdk::platform::Identifier,
        token_id: dash_sdk::platform::Identifier,
        balance: u64,
    ) {
        self.inner
            .token_balances
            .apply(identity_id, token_id, balance);
    }

    /// Shared handle to the encrypted secret store backing imported-key
    /// material. Most callers should reach for [`Self::single_key`]
    /// instead — this accessor exists for the migration engine
    /// (T-SK-02), which writes legacy WIFs back into the vault.
    pub fn secret_store(&self) -> &Arc<SecretStore> {
        &self.inner.secret_store
    }

    /// The just-in-time secret chokepoint. O(1)-clone handle; signing,
    /// shielded bind, and DashPay derivation reach for this to obtain
    /// plaintext through [`SecretAccess::with_secret`] /
    /// [`SecretAccess::with_secret_session`] rather than any long-lived
    /// seed cache.
    pub fn secret_access(&self) -> SecretAccess {
        self.inner.secret_access.clone()
    }

    /// Test seam: the frame loop this backend reports to for its life.
    #[cfg(test)]
    pub(crate) fn frame_loop_for_test(&self) -> SenderAsync<TaskResult> {
        self.inner.task_result_sender.clone()
    }

    /// Clear every session-cached secret in the JIT chokepoint, zeroizing
    /// them. Called on network switch and teardown (the `AppContext` drops
    /// the per-network backend on switch, but this is the explicit, eager
    /// belt-and-suspenders path the design mandates).
    pub fn forget_all_secrets(&self) {
        self.inner.secret_access.forget_all();
    }

    /// Read persisted HD metadata rows for hydration, preserving password
    /// fields from legacy envelopes that V1 metadata omits. Runs inside the
    /// hydration callback, so it uses the raw metadata view (the backend-bound
    /// one would re-enter the wallet context's writer).
    fn load_wallet_metadata(
        &self,
    ) -> Result<Vec<(WalletSeedHash, crate::model::wallet::meta::WalletMeta)>, TaskError> {
        // This view shares the outer writer lock without acquiring it again.
        let metadata = WalletMetaView::new(&self.inner.app_kv);
        let seeds = self.wallet_seeds();
        let mut metadata_rows = Vec::new();
        for (seed_hash, mut meta) in metadata.list(self.inner.network) {
            // V1 metadata omits password fields; preserve them before
            // the legacy envelope is removed by a successful unlock.
            if !meta.uses_password && seeds.scheme(&seed_hash)? == secret_seam::SecretScheme::Absent
            {
                match seeds.legacy_envelope_get(&seed_hash) {
                    Ok(Some(envelope)) if envelope.uses_password => {
                        meta.uses_password = true;
                        meta.password_hint = envelope.password_hint;
                        metadata.set_migrated(self.inner.network, &seed_hash, &meta)?;
                    }
                    Ok(_) => {}
                    Err(TaskError::WalletSeedStorage { source })
                        if matches!(source.as_ref(), SecretStoreError::MalformedVault) =>
                    {
                        tracing::warn!(
                            seed_hash = %hex::encode(seed_hash),
                            error = ?source,
                            "Malformed legacy wallet envelope; skipping password prompt metadata",
                        );
                        continue;
                    }
                    Err(error) => return Err(error),
                }
            }
            metadata_rows.push((seed_hash, meta));
        }
        Ok(metadata_rows)
    }

    /// View over the single-key (imported WIF) operations. The view
    /// borrows the secret store, the in-memory address index, and the
    /// cross-network app k/v sidecar that persists imported-key metadata;
    /// all three are cheap to construct, so callers can build one per
    /// operation. Passphrase-protected signing goes through
    /// [`Self::sign_single_key`] (the JIT chokepoint), not this view.
    pub fn single_key(&self) -> SingleKeyView<'_> {
        SingleKeyView {
            context: &self.inner.wallet_context,
            secret_store: &self.inner.secret_store,
            network: self.inner.network,
            app_kv: Some(&self.inner.app_kv),
        }
    }

    /// Sign a 32-byte digest with the imported key at `address`, obtaining
    /// the key just-in-time through the JIT chokepoint. A passphrase-
    /// protected key prompts once; an unprotected key signs with no prompt
    /// (the chokepoint's unprotected fast-path). The decrypted key is
    /// borrowed by a [`DetSigner`] for the single sign and zeroized when the
    /// scope ends.
    ///
    /// Has no production caller yet — single-key *send* is still stubbed
    /// upstream — but is the documented signing chokepoint for that flow and
    /// is exercised by unit tests until it is un-gated.
    pub async fn sign_single_key(
        &self,
        address: &str,
        msg: &[u8; 32],
    ) -> Result<secp256k1::ecdsa::Signature, TaskError> {
        let scope = SecretScope::SingleKey {
            address: address.to_string(),
        };
        self.inner
            .secret_access
            .with_secret(&scope, |plaintext| {
                let signer = DetSigner::from_held(plaintext, self.inner.network);
                signer
                    .sign_single_key_ecdsa(msg)
                    .map_err(|source| TaskError::SingleKeySignFailed { source })
            })
            .await
    }

    /// View over the DET-owned wallet-metadata sidecar (alias /
    /// `is_main` / `core_wallet_name`). Backed by the cross-network
    /// app-level k/v store; see [`WalletMetaView`] (T-W-00) for the
    /// key schema. The view borrows a shared `Arc<DetKv>` handle, so
    /// callers may build one per operation rather than threading it.
    pub fn wallet_meta(&self) -> WalletMetaView<'_> {
        WalletMetaView::with_context(
            &self.inner.app_kv,
            &self.inner.wallet_context,
            self.inner.network,
        )
    }

    /// View over the DET-owned identity-metadata sidecar (the password hint for
    /// an identity whose keys are password-protected). Backed by the
    /// same cross-network app-level k/v store as [`Self::wallet_meta`]; see
    /// [`IdentityMetaView`] for the key schema. Display-only — it never gates
    /// whether a sign-time prompt fires (the vault scheme does).
    pub fn identity_meta(&self) -> IdentityMetaView<'_> {
        IdentityMetaView::new(&self.inner.app_kv)
    }

    /// Refresh the JIT chokepoint's identity prompt-copy index with the loaded
    /// identities (alias) and their persisted hints ([`Self::identity_meta`]),
    /// keeping the entries of other identities still in `roster` and dropping
    /// the rest. Display-only: it never decides whether to prompt (the vault
    /// scheme does). Best-effort — a missing hint degrades to "no hint", never
    /// an error. Called whenever identities are (re)loaded so the sign-time
    /// prompt for an opted-in identity shows its label and hint.
    /// `roster` must be sorted by identity ID.
    pub fn seed_identity_prompt_index(
        &self,
        identities: &[crate::model::qualified_identity::QualifiedIdentity],
        roster: &[[u8; 32]],
    ) {
        use dash_sdk::dpp::identity::accessors::IdentityGettersV0;
        let network = self.inner.network;
        let meta_view = self.identity_meta();
        let index: std::collections::BTreeMap<[u8; 32], secret_access::PromptMeta> = identities
            .iter()
            .map(|qi| {
                let id = qi.identity.id().to_buffer();
                let password_hint = meta_view.get(network, &id).and_then(|m| m.password_hint);
                (
                    id,
                    secret_access::PromptMeta {
                        alias: Some(
                            qi.display_name_label(
                                self.dashpay_view()
                                    .cached_display_name(&qi.identity.id())
                                    .as_deref(),
                            ),
                        ),
                        password_hint,
                    },
                )
            })
            .collect();
        self.inner
            .secret_access
            .merge_identity_prompt_index(roster, index);
    }

    /// View over the DET-owned identity-authentication public-key cache
    /// (D4b). Backed by the same cross-network app-level k/v store as
    /// [`Self::wallet_meta`], keyed per wallet under
    /// `DetScope::Wallet(seed_hash)`; see [`AuthPubkeyCacheView`] for the
    /// key schema. The cache memoises the hardened-path identity-auth
    /// pubkeys so the steady-state read is seed-free.
    pub fn auth_pubkey_cache(&self) -> AuthPubkeyCacheView<'_> {
        AuthPubkeyCacheView::new(
            &self.inner.app_kv,
            &self.inner.auth_pubkey_cache_lock,
            &self.inner.wallet_context,
        )
    }

    /// View over the DET-owned avatar image cache. Backed by the
    /// same cross-network app-level k/v store as [`Self::wallet_meta`], keyed
    /// by avatar URL under [`DetScope::Global`]. Upstream persists only the
    /// avatar hash and fingerprint, never the bytes, so this is the only place
    /// a contact's avatar image survives offline / between views.
    pub fn avatar_cache(&self) -> AvatarCacheView<'_> {
        AvatarCacheView::new(&self.inner.app_kv)
    }

    /// View over the DET-owned contact-profile cache. A contact's
    /// profile belongs to an out-of-wallet identity and is never rehydrated
    /// upstream, so this cache is the only offline source of a contact's
    /// display name, avatar URL, bio, and DPNS username between network reads.
    pub fn contact_profile_cache(&self) -> ContactProfileCacheView<'_> {
        ContactProfileCacheView::new(&self.inner.app_kv)
    }

    /// View over the encrypted HD wallet seed vault (T-W-00.5-v2).
    /// Each wallet's full seed envelope (ciphertext + salt + nonce +
    /// `uses_password` + hint + master xpub) lives behind one upstream
    /// `SecretStore` entry keyed by `WalletId(seed_hash)`. The vault's
    /// Argon2id + XChaCha20-Poly1305 layer protects the envelope at
    /// rest; DET's own AES-GCM envelope is preserved inside it so the
    /// per-wallet password UX is unchanged.
    pub fn wallet_seeds(&self) -> WalletSeedView<'_> {
        WalletSeedView::new(&self.inner.secret_store)
    }

    /// Per-network storage directory under `<data_dir>/spv/<network>/`.
    ///
    /// Hosts only the disposable `dash-spv` chain cache (headers, filters,
    /// blocks, masternode state, peers) and DET's two retired legacy shielded
    /// files — everything here is resyncable. The durable wallet databases are
    /// deliberately elsewhere: see [`wallet_database_path`].
    pub fn spv_storage_dir(&self) -> &std::path::Path {
        &self.inner.spv_storage_dir
    }

    /// Read the persisted [`SelectedWallet`] pointer for this network.
    ///
    /// Returns [`SelectedWallet::default`] (both fields `None`) when the
    /// blob is absent (fresh install, never selected) or the stored
    /// value fails to decode (corrupt / future schema). Backed by the
    /// same per-network [`SqlitePersister`] as wallet state — selection
    /// is per-network by construction, no key prefix needed.
    pub fn get_selected_wallet(&self) -> SelectedWallet {
        kv::kv_get_or_default(
            &self.kv(),
            DetScope::Global,
            SelectedWallet::KV_KEY,
            "selected_wallet",
        )
    }

    /// Persist the [`SelectedWallet`] pointer to this network's wallet
    /// k/v store.
    pub fn set_selected_wallet(&self, selected: &SelectedWallet) -> Result<(), KvAdapterError> {
        self.kv()
            .put(DetScope::Global, SelectedWallet::KV_KEY, selected)
    }

    /// Read the persisted [`SelectedIdentity`] pointer for this network.
    ///
    /// Returns [`SelectedIdentity::default`] (`None`) when the blob is absent
    /// (fresh install, never selected) or fails to decode. Backed by the same
    /// per-network persister as wallet state — selection is per-network by
    /// construction.
    pub fn get_selected_identity(&self) -> SelectedIdentity {
        kv::kv_get_or_default(
            &self.kv(),
            DetScope::Global,
            SelectedIdentity::KV_KEY,
            "selected_identity",
        )
    }

    /// Persist the [`SelectedIdentity`] pointer to this network's wallet
    /// k/v store.
    pub fn set_selected_identity(&self, selected: &SelectedIdentity) -> Result<(), KvAdapterError> {
        self.kv()
            .put(DetScope::Global, SelectedIdentity::KV_KEY, selected)
    }

    /// Resolve a quorum public key from the upstream SPV masternode state.
    /// This is the SDK proof-verification path (fed by `SpvProvider`).
    pub async fn get_quorum_public_key(
        &self,
        quorum_type: u32,
        quorum_hash: [u8; 32],
        core_chain_locked_height: u32,
    ) -> Result<[u8; 48], TaskError> {
        self.inner
            .pwm
            .spv()
            .get_quorum_public_key(quorum_type, quorum_hash, core_chain_locked_height)
            .await
            .map_err(|e| TaskError::WalletBackend {
                source: Arc::new(e),
            })
    }

    /// Masternode identity ids in the current deterministic masternode list,
    /// each mapped to whether it is an evonode. `None` until the list has synced.
    pub async fn masternode_list_membership(
        &self,
    ) -> Option<std::collections::BTreeMap<dash_sdk::platform::Identifier, bool>> {
        #[cfg(test)]
        if let Some((_, id, evonode)) = *self.inner.node_import_fixture.lock().unwrap() {
            return Some(std::collections::BTreeMap::from([(id, evonode)]));
        }
        let summaries = self.inner.pwm.spv().masternode_list_summaries().await?;
        Some(membership_from_summaries(summaries))
    }

    #[cfg(test)]
    pub(crate) fn set_node_import_fixture(&self, ready: bool, id: dash_sdk::platform::Identifier) {
        *self.inner.node_import_fixture.lock().unwrap() = Some((ready, id, true));
    }

    #[cfg(test)]
    pub(crate) fn set_node_import_type_fixture(
        &self,
        ready: bool,
        id: dash_sdk::platform::Identifier,
        evonode: bool,
    ) {
        *self.inner.node_import_fixture.lock().unwrap() = Some((ready, id, evonode));
    }

    /// Classify membership only across an unchanged, fully current SPV session.
    pub(crate) async fn node_import_membership(
        &self,
        identity_id: dash_sdk::platform::Identifier,
    ) -> NodeImportMembership {
        #[cfg(test)]
        if let Some((ready, id, evonode)) = *self.inner.node_import_fixture.lock().unwrap() {
            return if !ready {
                NodeImportMembership::Unknown
            } else if id == identity_id {
                NodeImportMembership::Confirmed(evonode)
            } else {
                NodeImportMembership::NotListed
            };
        }
        let spv = self.inner.pwm.spv();
        let session = spv.run_session();
        let running = spv.is_running();
        let before = node_import_tip(spv.sync_progress().await.as_ref());
        let membership = self.masternode_list_membership().await;
        let after = node_import_tip(spv.sync_progress().await.as_ref());
        stable_node_import_membership(
            (session, running, before),
            (spv.run_session(), spv.is_running(), after),
            membership
                .as_ref()
                .map(|list| list.get(&identity_id).copied()),
        )
    }

    /// Whether chain sync has not yet reached the tip.
    pub async fn is_syncing(&self) -> bool {
        match self.inner.pwm.spv().sync_progress().await {
            Some(p) => !p.is_synced(),
            None => false,
        }
    }

    /// The error for a wallet the backend has not registered, naming the
    /// wallet the caller asked for so a user with several wallets open knows
    /// which one it is. A password-protected wallet that is still locked gets
    /// [`TaskError::WalletLockedNotLoaded`], because only unlocking registers
    /// it; every other wallet gets [`TaskError::WalletNotLoaded`].
    ///
    /// Lock scope: the alias and the wallet handle are committed
    /// [`WalletContext`](wallet_context::WalletContext) snapshots, which never
    /// take the writer mutex and are released before the handle is touched.
    /// The handle is only `try_read`: this runs under whatever the caller
    /// already holds, so it must never wait on a wallet lock. A busy handle
    /// reads as not locked and falls back to `WalletNotLoaded`.
    fn wallet_not_loaded(&self, seed_hash: &WalletSeedHash) -> TaskError {
        let wallets = &self.inner.wallet_context;
        let label = wallet_label(&wallets.hd_alias(seed_hash).unwrap_or_default(), seed_hash);
        let locked = wallets.hd_wallet(seed_hash).is_some_and(|wallet| {
            wallet
                .try_read()
                .is_ok_and(|wallet| wallet.requires_password_unlock())
        });
        if locked {
            TaskError::WalletLockedNotLoaded {
                wallet_label: label,
            }
        } else {
            TaskError::WalletNotLoaded {
                wallet_label: label,
            }
        }
    }

    /// Map a DET `WalletSeedHash` to the upstream wallet handle.
    async fn resolve_wallet(
        &self,
        seed_hash: &WalletSeedHash,
    ) -> Result<Arc<platform_wallet::PlatformWallet>, TaskError> {
        // The guard drops before the error path reads the meta sidecar.
        let wallet_id = self.inner.id_map.read()?.get(seed_hash).copied();
        let wallet_id = wallet_id.ok_or_else(|| self.wallet_not_loaded(seed_hash))?;
        self.inner
            .pwm
            .get_wallet(&wallet_id)
            .await
            .ok_or(TaskError::WalletStateInconsistent)
    }

    /// Derive the next unused receive address for the wallet's default BIP-44
    /// account, as a DET address string.
    pub async fn next_receive_address(
        &self,
        seed_hash: &WalletSeedHash,
    ) -> Result<String, TaskError> {
        let wallet = self.resolve_wallet(seed_hash).await?;
        let addr = wallet
            .core()
            .next_receive_address_for_account(DEFAULT_BIP44_ACCOUNT)
            .await
            .map_err(|e| TaskError::WalletBackend {
                source: Arc::new(e),
            })?;
        Ok(addr.to_string())
    }

    /// The BIP-44 external (receive) addresses SPV currently watches for the
    /// wallet's default account, as DET address strings.
    ///
    /// This is the SPV-monitored gap-limit window: only deposits to one of
    /// these addresses are seen by the wallet. The Receive flow must only ever
    /// hand out an address from this set — see the funds-safety regression in
    /// `tests/backend-e2e/wallet_tasks.rs`.
    ///
    /// Takes the upstream manager's blocking read lock, so this is for sync
    /// (UI-thread) callers only — never call it from inside a tokio task. From
    /// async, wrap it in `tokio::task::block_in_place`.
    pub fn monitored_receive_addresses(
        &self,
        seed_hash: &WalletSeedHash,
    ) -> Result<Vec<String>, TaskError> {
        use dash_sdk::dpp::key_wallet::account::{AccountType, StandardAccountType};

        let wallet_id = self.inner.id_map.read()?.get(seed_hash).copied();
        let wallet_id = wallet_id.ok_or_else(|| self.wallet_not_loaded(seed_hash))?;
        let standard = AccountType::Standard {
            index: ChildIndex::new_const(DEFAULT_BIP44_ACCOUNT),
            standard_account_type: StandardAccountType::BIP44Account,
        };
        let addresses = self
            .inner
            .pwm
            .account_address_pools_blocking(&wallet_id, &standard)
            .into_iter()
            // pool_type 0 == External (receive); change addresses are pool 1.
            .filter(|pool| pool.pool_type == 0)
            .flat_map(|pool| pool.addresses.into_iter().map(|info| info.address))
            .collect();
        Ok(addresses)
    }

    /// Register every established contact's DIP-15 receiving account so the SPV
    /// layer watches the addresses each contact pays us at.
    ///
    /// The receiving-account path `m/9'/coin'/15'/0'/owner/friend` is hardened.
    /// DET derives its xpub from a seed-built wallet inside the JIT seed scope,
    /// then adds it to the rehydrated managed state through
    /// `ManagedAccountOperations`: the contained seed-bearing derivation
    /// exception, sibling to
    /// [`Self::provision_identity_funding_account`].
    ///
    /// DET rebuilds these monitored accounts from established contacts on every
    /// cold boot / unlock and skips keys already in the account map. Only
    /// **newly-added** accounts trigger a
    /// `bump_monitor_revision`: the `dash-spv` mempool sync manager (shared via
    /// one `Arc`) checks the aggregate revision on each 100ms tick and rebuilds
    /// the peer bloom filter when it changes. The tick only runs when the mempool
    /// manager is in `SyncState::Synced`; if registration happens before SPV sync
    /// completes, the accounts are already in the wallet when `activate_all_peers`
    /// sends the initial `FilterLoad` at `SyncEvent::FiltersSyncComplete`, so
    /// the addresses are watched regardless of sync phase.
    ///
    /// The caller must already hold the wallet's JIT seed (this runs inside
    /// `bootstrap_wallet_addresses_jit`'s secret scope), so a locked wallet is
    /// never reached and never prompted. `contacts` are `(owner, contact)`
    /// identity-id pairs. Returns the number of **newly-inserted** accounts
    /// (0 on idempotent re-registration).
    pub(crate) async fn register_contact_receiving_accounts(
        &self,
        seed_hash: &WalletSeedHash,
        seed: &[u8; 64],
        contacts: &[(
            dash_sdk::platform::Identifier,
            dash_sdk::platform::Identifier,
        )],
    ) -> Result<usize, TaskError> {
        use dash_sdk::dpp::key_wallet::AccountType;
        if contacts.is_empty() {
            return Ok(0);
        }
        let network = self.inner.network;
        let wallet = self.resolve_wallet(seed_hash).await?;
        let wallet_id = wallet.wallet_id();

        // The DIP-15 receiving path is hardened, so derive the account xpubs
        // from a signable seed-built wallet — the live wallet is watch-only and
        // cannot derive hardened paths. Built once, reused for every contact.
        let seed_wallet = self.seed_wallet(seed)?;

        let mut accounts = Vec::with_capacity(contacts.len());
        for (owner, contact) in contacts {
            // Account 0': upstream `DashpayReceivingFunds` hardcodes account 0'
            // and every DET caller has only ever used account 0.
            let account_type = AccountType::DashpayReceivingFunds {
                index: ChildIndex::ZERO,
                user_identity_id: owner.to_buffer(),
                friend_identity_id: contact.to_buffer(),
            };
            let path = account_type.derivation_path(network);
            match seed_wallet.derive_extended_public_key(&path) {
                Ok(account_xpub) => accounts.push((account_type, account_xpub)),
                Err(error) => {
                    tracing::debug!(%error, "Skipping contact account: xpub derivation failed");
                }
            }
        }
        if accounts.is_empty() {
            return Ok(0);
        }

        // Register under the manager write lock, invalidating prior filter
        // coverage only for genuinely new accounts.
        let mut wm = wallet.wallet_manager().write().await;
        let info = wm
            .get_wallet_info_mut(&wallet_id)
            .ok_or(TaskError::WalletStateInconsistent)?;
        let newly_inserted =
            register_contact_accounts_in_managed_wallet(&mut info.core_wallet, accounts);
        Ok(newly_inserted)
    }

    /// Count `DashpayReceivingFunds` accounts currently registered in the
    /// wallet-manager for `seed_hash`. Used in integration tests to assert that
    /// [`Self::register_contact_receiving_accounts`] actually wired contacts
    /// into the live wallet-manager state.
    pub async fn dashpay_receiving_account_count(&self, seed_hash: &WalletSeedHash) -> usize {
        let Ok(wallet) = self.resolve_wallet(seed_hash).await else {
            return 0;
        };
        let wallet_id = wallet.wallet_id();
        let wm = wallet.wallet_manager().read().await;
        wm.get_wallet_info(&wallet_id)
            .map(|info| info.core_wallet.accounts.dashpay_receival_accounts.len())
            .unwrap_or(0)
    }

    /// Record a successfully-sent contact request in the upstream
    /// wallet-manager's in-memory `sent_contact_requests` map.
    ///
    /// After a contact-request state transition is accepted by Platform,
    /// the local `ManagedIdentity` must be updated so that `dashpay_sync`
    /// can later auto-establish the contact when the peer's reciprocal
    /// request arrives.  The upstream auto-establishment gate in
    /// `add_incoming_contact_request` only promotes an identity to
    /// `established_contacts` when `sent_contact_requests[peer]` already
    /// exists locally.  DET's custom `send_contact_request_with_proof`
    /// bypasses `IdentityWallet::send_contact_request_with_external_signer`
    /// and therefore never writes to that map without this explicit call.
    ///
    /// Non-fatal when the managed identity is not yet in the manager —
    /// logs a warning and returns `Ok(())` since the state transition was
    /// already committed to Platform.
    pub(crate) async fn record_sent_contact_request(
        &self,
        seed_hash: &WalletSeedHash,
        owner_id: &dash_sdk::platform::Identifier,
        contact_request: platform_wallet::ContactRequest,
    ) -> Result<(), TaskError> {
        self.record_contact_request(
            seed_hash,
            owner_id,
            contact_request,
            ContactRequestRecord::Sent,
        )
        .await
    }

    /// Shared body for [`Self::record_sent_contact_request`] and
    /// [`Self::record_incoming_contact_request`]: record `contact_request` on
    /// the given `direction` into `owner_id`'s local wallet-manager, persisting
    /// the resulting changeset.
    ///
    /// Non-fatal when the managed identity is not yet in the manager — logs a
    /// direction-specific warning and returns `Ok(())` since the state
    /// transition was already committed to Platform.
    async fn record_contact_request(
        &self,
        seed_hash: &WalletSeedHash,
        owner_id: &dash_sdk::platform::Identifier,
        contact_request: platform_wallet::ContactRequest,
        direction: ContactRequestRecord,
    ) -> Result<(), TaskError> {
        let wallet = self.resolve_wallet(seed_hash).await?;
        let wallet_id = wallet.wallet_id();
        let persister = wallet.persister().clone();
        let mut wm = wallet.wallet_manager().write().await;
        let info = wm
            .get_wallet_info_mut(&wallet_id)
            .ok_or(TaskError::WalletStateInconsistent)?;
        match info.identity_manager.managed_identity_mut(owner_id) {
            Some(managed) => {
                let recorded = match direction {
                    ContactRequestRecord::Sent => {
                        managed.add_sent_contact_request(contact_request, &persister)
                    }
                    ContactRequestRecord::Incoming => {
                        managed.add_incoming_contact_request(contact_request, &persister)
                    }
                };
                recorded.map_err(|e| TaskError::WalletBackend {
                    source: Arc::new(platform_wallet::PlatformWalletError::from_store_failure(
                        self.inner.wallet_persister.as_ref(),
                        e,
                    )),
                })?;
            }
            None => match direction {
                ContactRequestRecord::Sent => tracing::warn!(
                    owner_id = %owner_id,
                    "record_sent_contact_request: managed identity not \
                     found; state transition committed but local manager \
                     not updated",
                ),
                ContactRequestRecord::Incoming => tracing::warn!(
                    owner_id = %owner_id,
                    "record_incoming_contact_request: managed identity not \
                     found; auto-establishment will depend on dashpay_sync",
                ),
            },
        }
        Ok(())
    }

    /// Record a peer's incoming contact request in the accepter's local
    /// wallet-manager **before** sending the reciprocal request.
    ///
    /// Called by `accept_contact_request` with the sender's CR document
    /// that was just fetched from Platform.  Pre-populating
    /// `incoming_contact_requests[sender]` means that when
    /// `record_sent_contact_request` fires for the accepter's outgoing
    /// CR immediately afterwards, `add_sent_contact_request` finds the
    /// matching incoming entry and auto-establishes the contact
    /// in-process — no `dashpay_sync` round-trip required.
    ///
    /// Without this call the accept path has a dead-end: after
    /// `record_sent_contact_request` populates `sent[A]`,
    /// `sync_contact_requests` sees `sent[A]` and skips A's incoming
    /// document (its skip guard is `sent || incoming || established`),
    /// so `add_incoming_contact_request` is never called and
    /// `established_contacts` stays empty.
    ///
    /// Non-fatal when the managed identity is absent — logs a warning
    /// and returns `Ok(())`.
    pub(crate) async fn record_incoming_contact_request(
        &self,
        seed_hash: &WalletSeedHash,
        owner_id: &dash_sdk::platform::Identifier,
        contact_request: platform_wallet::ContactRequest,
    ) -> Result<(), TaskError> {
        self.record_contact_request(
            seed_hash,
            owner_id,
            contact_request,
            ContactRequestRecord::Incoming,
        )
        .await
    }

    /// Re-run the seedless watch-only load pass (idempotent): the upstream
    /// `load_from_persistor` rebuilds each wallet watch-only and re-provisions
    /// identity funding accounts per loaded wallet.
    pub async fn ensure_wallets_registered(&self, ctx: &Arc<AppContext>) -> Result<(), TaskError> {
        self.register_persisted_wallets(ctx).await
    }

    // -----------------------------------------------------------------
    // Read accessors — DET-typed display surface (P4a).
    //
    // These read the EventBridge-pushed `WalletSnapshot`. They are
    // synchronous, lock-free, and infallible: an absent (pre-first-sync)
    // snapshot yields empties, which the UI renders as "syncing". The
    // snapshot is DISPLAY-ONLY — coin selection / tx construction MUST go
    // through `send_payment` / `create_asset_lock_proof` (A04 gate).
    // -----------------------------------------------------------------

    /// Confirmed / unconfirmed / total balance for the wallet.
    pub fn wallet_balance(&self, seed_hash: &WalletSeedHash) -> DetWalletBalance {
        self.inner.snapshots.snapshot(seed_hash).balance
    }

    /// Generation of the latest event-pushed wallet snapshot.
    pub fn wallet_snapshot_generation(&self, seed_hash: &WalletSeedHash) -> u64 {
        self.inner.snapshots.snapshot(seed_hash).generation
    }

    /// Snapshot generation, exact builder-input composition, and its revision.
    pub fn asset_lock_probe_snapshot(
        &self,
        seed_hash: &WalletSeedHash,
    ) -> (u64, AssetLockInputState, u64) {
        let (generation, inputs, revision) =
            self.inner.snapshots.asset_lock_probe_snapshot(seed_hash);
        let spend_key = self.inner.spend_activity.quote_state(seed_hash).key;
        (generation, inputs.with_spend_key(spend_key), revision)
    }

    /// The revision a Core send Max quote is made against: the coins the
    /// pooled build can draw on and the operations that can move their
    /// reservations. Keyed on the coins, not the snapshot generation, so wallet
    /// events that leave them unchanged (new blocks, chainlocks) do not
    /// re-quote.
    pub fn core_send_quote_revision(&self, seed_hash: &WalletSeedHash) -> u64 {
        let coins = self.inner.snapshots.core_send_inputs_key(seed_hash);
        let spend_key = self.inner.spend_activity.quote_state(seed_hash).key;
        coins ^ spend_key.rotate_left(32)
    }

    /// The key a Max quote made now for `seed_hash` is valid under, or
    /// [`TaskError::SpendInProgress`] while an operation that can reserve its
    /// Core inputs is open.
    fn spend_quote_key(&self, seed_hash: &WalletSeedHash) -> Result<u64, TaskError> {
        self.inner.spend_activity.idle_quote_key(seed_hash)
    }

    /// The key a shield-from-Platform Max quote made now for `seed_hash` is
    /// valid under, or [`TaskError::SpendInProgress`] while a shield from its
    /// Platform balance is in flight.
    fn platform_shield_quote_key(&self, seed_hash: &WalletSeedHash) -> Result<u64, TaskError> {
        self.inner
            .platform_shield_activity
            .idle_quote_key(seed_hash)
    }

    /// Claim the top-up of `identity_id` from another wallet's funding for as
    /// long as the returned guard lives; an overlapping request is refused.
    fn begin_identity_top_up(
        &self,
        identity_id: dash_sdk::platform::Identifier,
    ) -> Result<IdentityTopUpGuard, TaskError> {
        let mut running = self
            .inner
            .top_ups_in_progress
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !running.insert(identity_id) {
            return Err(TaskError::IdentityTopUpAlreadyRunning { identity_id });
        }
        Ok(IdentityTopUpGuard {
            running: Arc::clone(&self.inner.top_ups_in_progress),
            identity_id,
        })
    }

    /// Mark an operation that can take or release Core input reservations
    /// on `seed_hash` for as long as the returned guard lives.
    fn begin_core_spend(&self, seed_hash: &WalletSeedHash) -> spend_activity::SpendGuard {
        self.inner.spend_activity.begin(seed_hash)
    }

    /// The shield-in-flight part of the key a shield-from-Platform Max quote
    /// is made against. The live Platform balances form the rest; they keep
    /// showing a shield's spent credits until a sync pass reads them back, so
    /// this moves when a shield opens and when it settles.
    pub fn platform_shield_quote_revision(&self, seed_hash: &WalletSeedHash) -> u64 {
        self.inner
            .platform_shield_activity
            .quote_state(seed_hash)
            .key
    }

    /// Mark a shield from `seed_hash`'s Platform balance in flight for as
    /// long as the returned guard lives: through the shield and the sync pass
    /// that reads its spend back, for as long as that pass is waited on (see
    /// `AppContext::shield_from_platform_then_sync`).
    pub(crate) fn begin_platform_shield(
        &self,
        seed_hash: &WalletSeedHash,
    ) -> spend_activity::SpendGuard {
        self.inner.platform_shield_activity.begin(seed_hash)
    }

    /// Full transaction history for the wallet (event-sourced).
    pub fn transaction_history(
        &self,
        seed_hash: &WalletSeedHash,
    ) -> Vec<crate::model::wallet::WalletTransaction> {
        self.inner
            .snapshots
            .snapshot(seed_hash)
            .transactions
            .clone()
    }

    /// Confirmation state of `txid` across every loaded wallet's history, or
    /// `None` when none of them has seen the transaction.
    ///
    /// Answers "did that payment land?" for a transaction whose broadcast
    /// outcome was ambiguous. Reads the same published history the wallet
    /// screen renders, so the answer can never contradict the row the user is
    /// looking at. Linear in the combined history length — for the occasional
    /// pending-confirmation watch, not a per-frame read.
    pub fn transaction_confirmation(
        &self,
        txid: &dash_sdk::dpp::dashcore::Txid,
    ) -> Option<crate::model::wallet::TransactionConfirmation> {
        self.inner.snapshots.transaction_confirmation_any(txid)
    }

    /// Startup hydration status for the display-only transaction history.
    pub fn transaction_history_status(
        &self,
        seed_hash: &WalletSeedHash,
    ) -> TransactionHistoryStatus {
        self.inner
            .snapshots
            .snapshot(seed_hash)
            .transaction_history_status
            .clone()
    }

    /// Current unspent outputs for the wallet. DISPLAY-ONLY — never feed
    /// these into coin selection (A04 fund-safety gate).
    pub fn utxos(&self, seed_hash: &WalletSeedHash) -> Vec<DetUtxo> {
        self.inner.snapshots.snapshot(seed_hash).utxos.clone()
    }

    /// Number of current unspent outputs for the wallet, without copying
    /// them. DISPLAY-ONLY, like [`Self::utxos`].
    pub fn utxo_count(&self, seed_hash: &WalletSeedHash) -> usize {
        self.inner.snapshots.utxo_count(seed_hash)
    }

    /// How many coins a pooled Core send of the wallet's whole balance
    /// spends, per the display snapshot. DISPLAY-ONLY: it prices the Core fee
    /// shown beside the Max; the Max itself comes from the backend quote.
    pub fn core_send_input_count(&self, seed_hash: &WalletSeedHash) -> usize {
        self.inner.snapshots.core_send_input_count(seed_hash)
    }

    /// UTXO-derived per-address balances for the wallet.
    pub fn address_balances(
        &self,
        seed_hash: &WalletSeedHash,
    ) -> std::collections::BTreeMap<dash_sdk::dpp::dashcore::Address, u64> {
        self.inner
            .snapshots
            .snapshot(seed_hash)
            .address_balances
            .clone()
    }

    /// Authoritative derivation path for every generated address of the wallet,
    /// from the lock-free display snapshot. Lets the account-summary view
    /// categorize funded addresses DET's `watched_addresses` bookkeeping has not
    /// indexed yet, so none are dropped from the per-category tab totals.
    pub fn address_paths(
        &self,
        seed_hash: &WalletSeedHash,
    ) -> std::collections::BTreeMap<
        dash_sdk::dpp::dashcore::Address,
        dash_sdk::dpp::key_wallet::bip32::DerivationPath,
    > {
        self.inner
            .snapshots
            .snapshot(seed_hash)
            .address_paths
            .clone()
    }

    /// Address paths belonging to this wallet, excluding contact accounts.
    pub fn owned_address_paths(
        &self,
        seed_hash: &WalletSeedHash,
    ) -> std::collections::BTreeMap<
        dash_sdk::dpp::dashcore::Address,
        dash_sdk::dpp::key_wallet::bip32::DerivationPath,
    > {
        self.inner
            .snapshots
            .snapshot(seed_hash)
            .owned_address_paths
            .clone()
    }

    /// The SPV-watched BIP-44 external (receive) addresses from the lock-free
    /// display snapshot, as strings.
    ///
    /// UI-thread safe (no blocking lock), unlike
    /// [`Self::monitored_receive_addresses`]. The Receive list reads this so it
    /// only ever shows watched addresses. Empty before the first sync publishes
    /// a snapshot — the UI then asks the backend to derive one.
    pub fn snapshot_monitored_receive_addresses(&self, seed_hash: &WalletSeedHash) -> Vec<String> {
        self.inner
            .snapshots
            .snapshot(seed_hash)
            .monitored_receive_addresses
            .clone()
    }

    /// Whether a (post-first-sync) snapshot has been published for the
    /// wallet. `false` ⇒ render the "syncing" state, not a zero balance.
    pub fn has_snapshot(&self, seed_hash: &WalletSeedHash) -> bool {
        self.inner.snapshots.has_snapshot(seed_hash)
    }

    /// Whether the wallet is registered with the upstream manager (its
    /// addresses are being watched by the `SpvRuntime`). This is the
    /// pre-sync registration signal — distinct from [`Self::has_snapshot`],
    /// which only flips after the first wallet event arrives.
    pub fn is_wallet_registered(&self, seed_hash: &WalletSeedHash) -> bool {
        self.inner
            .id_map
            .read()
            .map(|m| m.contains_key(seed_hash))
            .unwrap_or(false)
    }

    /// List the wallet's tracked asset locks (built, broadcast,
    /// instant-locked, chain-locked, or consumed). The upstream
    /// `AssetLockManager` is the single source of truth — the DET-side
    /// `Wallet.unused_asset_locks` mirror was removed.
    ///
    /// Async only: UI screens fetch this off the frame loop via
    /// [`WalletTask::ListTrackedAssetLocks`](crate::backend_task::wallet::WalletTask::ListTrackedAssetLocks).
    pub async fn list_tracked_asset_locks(
        &self,
        seed_hash: &WalletSeedHash,
    ) -> Result<Vec<platform_wallet::wallet::asset_lock::tracked::TrackedAssetLock>, TaskError>
    {
        let wallet = self.resolve_wallet(seed_hash).await?;
        Ok(wallet.asset_locks().list_tracked_locks().await)
    }

    /// Register (or update) an identity's watched-token list with the upstream
    /// `IdentitySyncManager` so its background loop fetches their balances.
    ///
    /// Idempotent and ordering-stable: a not-yet-registered identity is added
    /// fresh; an already-registered one has its watch list replaced via
    /// `update_watched_tokens`, which preserves the identity's
    /// `last_sync_unix` and per-token balances rather than resetting them to
    /// "syncing". Pass the full set of tokens DET tracks for the identity;
    /// passing an empty set clears the watch list.
    async fn register_identity_tokens(
        &self,
        identity_id: dash_sdk::platform::Identifier,
        token_ids: Vec<dash_sdk::platform::Identifier>,
    ) {
        let identity_sync = self.inner.pwm.identity_sync();
        if identity_sync
            .state_for_identity(&identity_id)
            .await
            .is_some()
        {
            identity_sync
                .update_watched_tokens(identity_id, token_ids)
                .await;
        } else {
            identity_sync
                .register_identity(identity_id, token_ids)
                .await;
        }
    }

    /// Stop the upstream `IdentitySyncManager` from watching a single
    /// `(identity, token)` pair so its background loop no longer fetches that
    /// token's balance and the pair drops out of the next published snapshot.
    ///
    /// Reads the identity's current watched-token set, removes `token_id`, and
    /// replaces the set via `update_watched_tokens` — which preserves the
    /// remaining tokens' cached balances. A no-op if the identity isn't
    /// registered or wasn't watching the token. Remove the local pair even
    /// when a transaction supplied a balance before watch registration.
    pub async fn unwatch_identity_token(
        &self,
        identity_id: dash_sdk::platform::Identifier,
        token_id: dash_sdk::platform::Identifier,
    ) {
        let identity_sync = self.inner.pwm.identity_sync();
        if let Some(state) = identity_sync.state_for_identity(&identity_id).await {
            let remaining: Vec<dash_sdk::platform::Identifier> = state
                .tokens
                .iter()
                .map(|info| info.token_id)
                .filter(|t| *t != token_id)
                .collect();
            if remaining.len() != state.tokens.len() {
                identity_sync
                    .update_watched_tokens(identity_id, remaining)
                    .await;
            }
        }
        self.inner.token_balances.remove(identity_id, token_id);
    }

    /// Observe the upstream slot and watch list in concurrency tests.
    #[cfg(test)]
    pub(crate) async fn token_sync_state_for_test(
        &self,
        identity: dash_sdk::platform::Identifier,
    ) -> (bool, Vec<dash_sdk::platform::Identifier>) {
        let sync = self.inner.pwm.identity_sync();
        let tokens = sync
            .state_for_identity(&identity)
            .await
            .map(|state| {
                state
                    .tokens
                    .into_iter()
                    .map(|token| token.token_id)
                    .collect()
            })
            .unwrap_or_default();
        (sync.is_syncing(), tokens)
    }

    /// Set the watch lists, run one upstream pass (after any pass upstream is
    /// already running), and republish DET's snapshot. Fails instead of
    /// reporting stale balances when a stop closes identity sync during the
    /// call, and names the identities whose balances the pass did not read.
    pub(crate) async fn sync_token_balances_now(
        &self,
        watch_sets: Vec<(
            dash_sdk::platform::Identifier,
            Vec<dash_sdk::platform::Identifier>,
        )>,
        wait_until: Option<tokio::time::Instant>,
    ) -> Result<Vec<dash_sdk::platform::Identifier>, TokenBalanceSyncError> {
        let store = &self.inner.token_balances;
        let identity_sync = self.inner.pwm.identity_sync();
        // Upstream reads only identities that watch a token.
        let requested: std::collections::BTreeSet<_> = watch_sets
            .iter()
            .filter(|(_, token_ids)| !token_ids.is_empty())
            .map(|(identity_id, _)| *identity_id)
            .collect();
        let admitted = self.inner.token_sync_admission.current();
        let before = store.load();
        let (_, synced) = store
            .load_with(async {
                for (identity_id, token_ids) in watch_sets {
                    store.restore_tracking(identity_id, &token_ids, &before);
                    self.register_identity_tokens(identity_id, token_ids).await;
                }
                // The baseline is read right before this refresh's own call,
                // so a pass upstream ran first does not count as this one.
                let wait_limit = match wait_until {
                    Some(deadline) => deadline
                        .checked_duration_since(tokio::time::Instant::now())
                        .ok_or(TokenBalanceSyncError::UpstreamPassStillRunning)?,
                    None => UPSTREAM_PASS_WAIT_LIMIT,
                };
                let (pre_pass, summary) = run_token_balance_sync_if_idle(
                    || identity_sync.is_syncing(),
                    || TokenBalanceStore::read_upstream(identity_sync),
                    || identity_sync.sync_now(),
                    platform_wallet::manager::identity_sync::IdentitySyncPassSummary::pass_ran,
                    &self.inner.token_sync_admission,
                    wait_limit,
                )
                .await?;
                let incoming = read_token_snapshot_if_admitted(
                    &self.inner.token_sync_admission,
                    admitted,
                    TokenBalanceStore::read_upstream(identity_sync),
                )
                .await?;
                Ok((
                    pre_pass,
                    incoming,
                    token_balance::refreshed_in_pass(&summary),
                ))
            })
            .await;
        let (pre_pass, incoming, refreshed) = synced?;
        store.replace(incoming, &pre_pass, &before, &refreshed);
        let unread: Vec<_> = requested.difference(&refreshed).copied().collect();
        if unread.is_empty() {
            Ok(requested.into_iter().collect())
        } else {
            Err(TokenBalanceSyncError::NotRead {
                unread,
                read: requested.intersection(&refreshed).copied().collect(),
            })
        }
    }

    /// The [`SecretScope`] that addresses the HD seed for `seed_hash`.
    fn hd_scope(seed_hash: &WalletSeedHash) -> SecretScope {
        SecretScope::HdSeed {
            seed_hash: *seed_hash,
        }
    }

    fn build_client_config(&self) -> ClientConfig {
        // Scan from genesis so historical wallet transactions are found via
        // compact block filters.
        let mut config = ClientConfig::new(self.inner.network)
            .with_storage_path(self.inner.spv_storage_dir.clone())
            .with_validation_mode(ValidationMode::Full)
            .with_start_height(0)
            .with_mempool_tracking(MempoolStrategy::BloomFilter);
        if let Some(peer) = self.inner.peer {
            config.add_peer(peer);
        }
        with_devnet_identity(config, self.inner.devnet_name.as_deref())
    }

    /// The configured devnet name for SPV, `None` off Devnet.
    fn spv_devnet_name(ctx: &Arc<AppContext>, network: Network) -> Option<String> {
        let cfg = ctx.config.read().ok()?;
        spv_devnet_name_from(network, cfg.devnet_name.as_deref())
    }

    /// Resolve an explicit SPV peer for local networks. Devnet/Regtest have
    /// no DNS seeds, so a `core_host` peer is required there; Mainnet/Testnet
    /// fall back to DNS-seed discovery (`None`).
    fn spv_primary_peer_socket(
        ctx: &Arc<AppContext>,
        network: Network,
    ) -> Option<std::net::SocketAddr> {
        use std::net::ToSocketAddrs;
        /// Default Core P2P port on Devnet.
        const DEVNET_P2P_PORT: u16 = 20001;
        /// Default Core P2P port on Regtest.
        const REGTEST_P2P_PORT: u16 = 19899;

        let port = match network {
            Network::Devnet => DEVNET_P2P_PORT,
            Network::Regtest => REGTEST_P2P_PORT,
            _ => return None,
        };
        let cfg = ctx.config.read().ok()?;
        let host = cfg.core_host.as_deref()?;
        format!("{host}:{port}").to_socket_addrs().ok()?.next()
    }

    fn resolve_spv_storage_dir(
        app_data_dir: &Path,
        network: Network,
    ) -> Result<std::path::PathBuf, TaskError> {
        let dir = spv_storage_dir(app_data_dir, network);
        // Create (and lock down) the shared `spv` root before the network directory.
        for directory in [spv_root_dir(app_data_dir), dir.clone()] {
            crate::app_dir::ensure_data_dir_exists(&directory)
                .map_err(|source| TaskError::FileSystem { source })?;
        }
        Ok(dir)
    }
}

/// Registers contact accounts and returns how many were newly inserted.
fn register_contact_accounts_in_managed_wallet(
    info: &mut dash_sdk::dpp::key_wallet::wallet::managed_wallet_info::ManagedWalletInfo,
    accounts: impl IntoIterator<
        Item = (
            dash_sdk::dpp::key_wallet::AccountType,
            dash_sdk::dpp::key_wallet::bip32::ExtendedPubKey,
        ),
    >,
) -> usize {
    let mut newly_inserted = 0;
    for (account_type, account_xpub) in accounts {
        match add_contact_receiving_account(info, account_type, account_xpub) {
            Ok(Some(_)) => newly_inserted += 1,
            Ok(None) => {}
            Err(error) => {
                tracing::debug!(%error, "Skipping contact account: managed insert failed");
            }
        }
    }
    newly_inserted
}

/// Adds one `DashpayReceivingFunds` account to managed state.
///
/// Returns its key for a new insertion and `None` when the key already exists.
/// Any other account variant returns `InvalidParameter`.
fn add_contact_receiving_account(
    info: &mut dash_sdk::dpp::key_wallet::wallet::managed_wallet_info::ManagedWalletInfo,
    account_type: dash_sdk::dpp::key_wallet::AccountType,
    account_xpub: dash_sdk::dpp::key_wallet::bip32::ExtendedPubKey,
) -> Result<
    Option<dash_sdk::dpp::key_wallet::account::account_collection::DashpayAccountKey>,
    dash_sdk::dpp::key_wallet::error::Error,
> {
    use dash_sdk::dpp::key_wallet::account::account_collection::DashpayAccountKey;
    use dash_sdk::dpp::key_wallet::wallet::managed_wallet_info::ManagedAccountOperations;

    let dash_sdk::dpp::key_wallet::AccountType::DashpayReceivingFunds {
        index,
        user_identity_id,
        friend_identity_id,
    } = account_type
    else {
        // Validate at this seam so future callers cannot register a non-contact account.
        return Err(dash_sdk::dpp::key_wallet::error::Error::InvalidParameter(
            "contact receiving account type required".to_owned(),
        ));
    };
    let key = DashpayAccountKey {
        index,
        user_identity_id,
        friend_identity_id,
    };
    // Convert upstream's duplicate InvalidParameter into DET's idempotent no-op result.
    if info.accounts.dashpay_receival_accounts.contains_key(&key) {
        return Ok(None);
    }

    info.add_managed_account_from_xpub(account_type, account_xpub)?;
    Ok(Some(key))
}

/// The BIP44 account-0 extended public key among `accounts`, or `None` when
/// there is no BIP44 account-0.
///
/// The single definition of the fund-routing gate's account predicate: DET
/// resolves a watch-only wallet to its seed by matching this exact account
/// xpub, so the predicate must not drift between the seedless-load path and the
/// pre-registration probe.
fn bip44_account0_xpub<'a>(
    accounts: impl IntoIterator<Item = &'a dash_sdk::dpp::key_wallet::Account>,
) -> Option<dash_sdk::dpp::key_wallet::bip32::ExtendedPubKey> {
    use dash_sdk::dpp::key_wallet::account::{AccountType, StandardAccountType};
    accounts
        .into_iter()
        .find(|a| {
            matches!(
                a.account_type,
                AccountType::Standard {
                    index: ChildIndex::ZERO,
                    standard_account_type: StandardAccountType::BIP44Account,
                }
            )
        })
        .map(|a| a.account_xpub)
}

/// Classify upstream's refusal to shield more than the Platform addresses can
/// fund, stating the planner's own maximum from `preflight` — a plan taken
/// after the refusal, since the refusal's `available` is the usable balance
/// with the fee reserve still in it, or the whole account balance when no
/// address can keep the reserve back. Without a plan there is no trustworthy
/// maximum, so the refusal keeps the generic envelope; with a plan that can
/// shield nothing, there is no Max to point to. A later plan whose maximum
/// covers `amount` does not show which check refused it: a selected input may
/// have held less than its cached balance, or a sync may have raised the
/// cached maximum between the refusal and this plan. Either way no maximum is
/// stated. Pure — unit-testable.
fn shield_capacity_exceeded_error(
    source: platform_wallet::error::PlatformWalletError,
    preflight: Result<
        platform_wallet::ShieldedShieldPreflight,
        platform_wallet::error::PlatformWalletError,
    >,
    amount: u64,
) -> TaskError {
    match preflight {
        Ok(preflight) if preflight.can_shield && preflight.max_shieldable_credits > 0 => {
            if amount > preflight.max_shieldable_credits {
                TaskError::ShieldFromPlatformCapacityExceeded {
                    max_shieldable: preflight.max_shieldable_credits,
                    source: Box::new(source),
                }
            } else {
                // The later plan covers the amount, so the refusal came from a
                // live input shortfall or an earlier, smaller snapshot.
                TaskError::ShieldFromPlatformBalanceChanged {
                    source: Box::new(source),
                }
            }
        }
        Ok(_) => TaskError::ShieldFromPlatformNothingShieldable {
            source: Box::new(source),
        },
        Err(_) => TaskError::WalletBackend {
            source: Arc::new(source),
        },
    }
}

/// Classify a failed shielded clear. Upstream refuses before clearing
/// anything while a shielded operation holds its admission or a sync pass
/// does not drain (that one after cancelling sync); every other failure may
/// come after part of the reset.
fn shielded_clear_error(e: PlatformWalletError, path: std::path::PathBuf) -> TaskError {
    match e {
        PlatformWalletError::ShieldedOperationInProgress
        | PlatformWalletError::ShutdownIncomplete(_) => TaskError::WalletDataClearShieldedBusy {
            source: Some(Arc::new(e)),
        },
        e => TaskError::WalletDataClearShieldedResetFailed {
            path,
            source: Arc::new(e),
        },
    }
}

/// Map a [`PlatformWalletError`] from any shielded operation to the correct
/// [`TaskError`] variant.
///
/// **Exhaustive — no `_` arm** on the outer match so a future upstream variant
/// addition forces a review here instead of silently falling through to
/// [`TaskError::WalletBackend`].
///
/// [`ShieldedSpendUnconfirmed`](platform_wallet::error::PlatformWalletError::ShieldedSpendUnconfirmed)
/// is pre-flighted before the exhaustive match because `operation` is
/// `&'static str` (not an enum): we copy it out without consuming `e`, then
/// route to the correct per-op `*ConfirmationUnknown` variant.  Unknown
/// `operation` values (future upstream ops) fall through to `WalletBackend`.
fn map_shielded_op_error(e: platform_wallet::error::PlatformWalletError) -> TaskError {
    use platform_wallet::error::PlatformWalletError as P;

    // Pre-flight: route ShieldedSpendUnconfirmed by operation name.
    // `operation` is `&'static str` (Copy) — extract without consuming `e`.
    let maybe_op = match &e {
        P::ShieldedSpendUnconfirmed { operation, .. } => Some(*operation),
        _ => None,
    };
    if let Some(op) = maybe_op {
        return match op {
            "shield" => TaskError::ShieldCreditsConfirmationUnknown {
                source: Box::new(e),
            },
            "transfer" => TaskError::ShieldedTransferConfirmationUnknown {
                source: Box::new(e),
            },
            "unshield" => TaskError::UnshieldConfirmationUnknown {
                source: Box::new(e),
            },
            "withdraw" => TaskError::ShieldedWithdrawalConfirmationUnknown {
                source: Box::new(e),
            },
            // Future operation name from a newer upstream — fall through to
            // WalletBackend rather than silently discarding the error.
            _ => TaskError::WalletBackend {
                source: Arc::new(e),
            },
        };
    }

    // Exhaustive match — no `_` arm.
    match e {
        P::ShieldedNotBound => TaskError::ShieldedNotBound,
        other @ P::ShieldedInsufficientBalance { available, required } => {
            TaskError::ShieldedInsufficientBalance { available, required, source: Box::new(other) }
        }
        other @ P::ShieldedNoUnspentNotes => TaskError::ShieldedNoUnspentNotes {
            source: Box::new(other),
        },

        other @ (P::AssetLockTooManyInputs { .. } | P::AssetLockFundsAwaitingFinality { .. } | P::AssetLockAbandonedBeforeSend { .. } | P::AssetLockAlreadyConsumed(_) | P::RefusedBeforeDispatch { .. } | P::PaymentAlreadyDispatched { .. }) => {
            payments::map_asset_lock_refusal_or(other, |other| TaskError::WalletBackend {
                source: Arc::new(other),
            })
        }

        // Only shielding from Platform raises this, and
        // `WalletBackend::shield_from_balance` intercepts it first through
        // [`shield_capacity_exceeded_error`]: its `available` is a gross
        // balance, not a maximum the user can act on.
        other @ P::PlatformShieldCapacityExceeded { .. } => TaskError::WalletBackend {
            source: Arc::new(other),
        },

        // Asset-lock finality failures (IS deadline / IS-expired / CL fallback).
        other @ (P::FinalityTimeout(_)
        | P::AssetLockProofWait(_)
        | P::AssetLockExpired(_)
        | P::AssetLockNotChainLocked { .. }) => TaskError::AssetLockFinalityTimeout {
            source: Box::new(other),
        },

        // Handled by the pre-flight above. Kept as a defensive fallthrough
        // rather than `unreachable!`: this is a funds-safety path, so if the
        // pre-flight ever stops covering a case it must degrade to the generic
        // wrapper, never panic mid-operation.
        other @ P::ShieldedSpendUnconfirmed { .. } => TaskError::WalletBackend {
            source: Arc::new(other),
        },

        // The funding core transaction's broadcast outcome is ambiguous. Its
        // inputs stay reserved upstream, so the user must wait for a sync to
        // reconcile rather than follow the generic envelope's retry advice.
        other @ (P::TransactionBroadcastUnconfirmed(_) | P::ShieldedIdentityCreateInputsConsumed { .. }) => {
            TaskError::TransactionConfirmationUnknown {
                // Upstream assembles and broadcasts the funding transaction
                // internally and returns no id, so this outcome cannot be
                // watched for a late confirmation.
                txid: None,
                source: Box::new(other),
            }
        }

        // Upstream refused to start a new identity-funded shield while an
        // earlier one is unresolved. Nothing was built or broadcast, so the
        // user must wait for the earlier payment rather than retry now.
        other @ P::ShieldedIdentityDebitPending { identity_id } => {
            TaskError::ShieldedIdentityDebitPending {
                identity_id: dash_sdk::platform::Identifier::from(identity_id),
                source: Box::new(other),
            }
        }

        // Durable recovery data is damaged or needs keys that are not loaded.
        // Retrying cannot help; the user must restore data or keys first.
        other @ P::ShieldedRecoveryCorrupted { account_index, .. } => {
            TaskError::ShieldedRecoveryCorrupted {
                account_index,
                source: Box::new(other),
            }
        }
        other @ P::ShieldedRecoveryKeysRequired { account_index, .. } => {
            TaskError::ShieldedRecoveryKeysRequired {
                account_index,
                source: Box::new(other),
            }
        }

        // A shielded funding was resumed to another recipient than the one its
        // asset lock recorded. Upstream pays nobody, and the same request is
        // refused every time, so the generic envelope's retry advice is wrong.
        other @ P::AssetLockRecipientMismatch { .. } => {
            TaskError::ShieldedFundingRecipientMismatch {
                source: Box::new(other),
            }
        }

        // A token operation keeps its SDK cause, so it is classified like any
        // SDK error; an unclassified one still names the operation.
        P::TokenOperationFailed { operation, source } => {
            TaskError::from_token_operation_failure(operation, source)
        }

        // An SDK error reaches the user the same way whichever layer returned
        // it. Shielding from Core broadcasts through the SDK, so a result that
        // could not be read comes back here as an SDK error; under the generic
        // envelope it would advise a retry, and a retried shield builds a new
        // lock and can shield the amount, and pay the fee, a second time.
        P::Sdk(sdk_error) => map_shielded_sdk_error(sdk_error),

        // Every remaining variant → generic WalletBackend wrapper.
        other @ (P::WalletCreation(_)
        | P::StaleReservation
        | P::InputMidBroadcast { .. }
        | P::AssetLockInputConflict { .. }
        | P::AssetLockInputContested { .. }
        | P::MasternodeListUnavailable
        | P::SeedBindingUnanswered { .. }
        | P::ContactSyncUnreachable { .. }
        | P::PersisterLoad(_)
        | P::AddressNonceMismatch { .. }
        | P::WalletNotFound(_)
        | P::WalletAlreadyExists(_)
        | P::IdentityAlreadyExists(_)
        | P::IdentityNotFound(_)
        | P::NoPrimaryIdentity
        | P::InvalidIdentityData(_)
        | P::ContactRequestNotFound(_)
        | P::IdentityIndexNotSet(_)
        | P::DashpayReceivingAccountAlreadyExists { .. }
        | P::DashpayExternalAccountAlreadyExists { .. }
        | P::AssetLockTransaction(_)
        | P::AssetLockNotTracked(_)
        | P::AssetLockFundingMismatch { .. }
        | P::TransactionBroadcast(_)
        | P::MasternodeWithdrawalUnconfirmed { .. }
        | P::TransactionBuild(_)
        | P::CoreInsufficientFunds { .. }
        | P::AssetLockInsufficientFunds { .. }
        | P::NoSpendableInputs { .. }
        | P::AddressSync(_)
        | P::AddressOperation(_)
        | P::OnlyOutputAddressesFunded { .. }
        | P::OnlyDustInputs { .. }
        | P::ChangeBelowMinimumOutput { .. }
        | P::InputSumOverflow
        | P::AddressNotFound(_)
        | P::KeyDerivation(_)
        | P::Persistence(_)
        | P::PersisterStore(_)
        | P::PersisterRestore(_)
        | P::SeedMismatch { .. }
        | P::WalletLocked
        | P::SpvAlreadyRunning
        | P::NoWalletsConfigured
        | P::SpvError(_)
        | P::TokenError(_)
        | P::ShieldedBuildError(_)
        | P::ShieldedBroadcastFailed(_)
        | P::ShieldedBroadcastUnconfirmed { .. }
        | P::ShieldedNoRecordedAnchor(_)
        | P::ShieldedSyncFailed(_)
        | P::ShieldedTreeUpdateFailed(_)
        | P::NoUsableSigningKey { .. }
        | P::AssetLockFeeAboveCeiling { .. }
        | P::NetworkProtocolVersionUnsupported { .. }
        | P::MasternodeVotingKeyNotInWallet { .. }
        | P::ShieldedPlanChanged { .. }
        | P::ShieldedSpendTooManyNotes { .. }
        | P::ShieldedWithdrawalAmountOutOfRange { .. }
        | P::WithdrawalAmountOutOfRange { .. }
        | P::PlatformAddressStateBusy
        | P::ShieldedStoreError(_)
        | P::ShieldedMerkleWitnessUnavailable(_)
        | P::ShieldedKeyDerivation(_)
        | P::CorePooledInsufficientFunds { .. }
        | P::InsufficientIdentityCredits { .. }
        | P::IdentityDiscoveryIncomplete { .. }
        | P::DpnsNameNotFound { .. }
        | P::ContestedNameNotTradable { .. }
        | P::DocumentNotForSale { .. }
        | P::DocumentPriceChanged { .. }
        | P::InvalidParameter(_)
        | P::MessageSigningAddressInvalid { .. }
        | P::MessageSigningMessageInvalid { .. }
        | P::MessageSigningKeyUnavailable { .. }
        | P::MessageSigningFailed { .. }
        | P::PersisterFlush(_)
        | P::IdentityBalanceUnavailable(_)
        | P::InvitationNetworkMismatch { .. }
        | P::QuorumNotVerified { .. }
        | P::SpvProcessRestartRequired(_)
        // Variants introduced by the move to Platform `v5.2-dev`. None is raised by
        // an operation this map serves as a Platform rejection or a pending
        // outcome DET can watch, so they take the generic envelope like their
        // siblings above (`AssetLockInsufficientFunds`, `WalletNotFound`,
        // `ShieldedBroadcastUnconfirmed`).
        | P::AccountNotFound(_)
        | P::WalletRemovedBeforeSend(_)
        | P::ShieldedBroadcastMaybeDelivered(_)
        | P::DocumentEraseBusy
        | P::DecisionProposalNotFound { .. }
        | P::PreparedPaymentAddressTaken(_)
        | P::PrivateContactPaymentsNotRestored
        | P::PrivateContactRecoveryUnsupported
        | P::PrivateContactRequestNeedsPrivateReply(_)
        | P::PrivateContactRequestPending(_)
        | P::PrivateContactStoreNotRead(_)
        | P::PublicContactRequestUnconfirmed(_)
        | P::ShutdownIncomplete(_)
        // Variants introduced by Platform `v5.2-dev` d6556f98. None is a
        // pending outcome DET can watch, so they take the generic envelope too.
        | P::InvitationClaimedByThisWallet { .. }
        | P::InvitationAlreadyClaimed { .. }
        | P::InvitationKeysAlreadyRegistered { .. }
        | P::InvitationNotReady(_)
        | P::DashpayAccountBuild { .. }
        | P::IdentityLookupFailed { .. }
        | P::ContractNotFound { .. }
        | P::DocumentNotFound { .. }
        | P::BalanceHistoryInconsistentHeights { .. }
        | P::ShieldedTipPending
        | P::ShieldedBalanceBusy
        | P::ShieldedTipRecipientMismatch { .. }
        | P::ShieldedSpendNotExecuted { .. }
        | P::ShieldedTooManyNotes { .. }
        | P::ShieldedProtocolVersionMismatch { .. }
        | P::TokenShieldedPoolDisabled { .. }
        | P::TokenConfigurationUnavailable { .. }
        | P::TokenShieldedInsufficientBalance { .. }
        | P::TokenShieldedPoolSpendPending { .. }
        | P::ShieldedOperationInProgress
        // Variants introduced by Platform `v5.2-dev` e6456e49: identity
        // registration and shielded token minting, neither served by this map.
        | P::IdentityKeysNeedNewerSdkVersion { .. }
        | P::IdentityFundingBelowMinimum { .. }
        | P::WalletRemovedBeforeKeysStored(_)
        | P::TokenMintToPoolNotPermitted { .. }
        // Variants introduced by Platform `v5.2-dev` de5371a3. None is a
        // pending outcome DET can watch or a refusal a shielded operation
        // raises, and DET uses neither key exchanges nor post-quantum
        // addresses, so they take the generic envelope too.
        | P::CoreFundsAwaitingFinality { .. }
        | P::P2pqkhAddressStorageUnsupported
        | P::AssetLockConsumptionUnknown(_)
        | P::AssetLockRecipientUnknown(_)
        | P::AssetLockIdentityRecipientMismatch { .. }
        | P::AssetLockIdentityNotLoaded { .. }
        | P::IdentityUpdateKeysAlreadyHeld { .. }
        | P::NewIdentityClassicalDashPayKeys { .. }
        | P::TokenBurnFromPoolNotPermitted { .. }
        | P::KeyExchangeNoShieldedFunds { .. }
        | P::KeyExchangeSecretNotReopened { .. }
        | P::KeyExchangeSecretNotYetReopened { .. }
        | P::KeyExchangeNotKept { .. }
        | P::KeyExchangeSigningKeyMissing { .. }
        | P::KeyExchangeRecipientKeyMissing { .. }
        | P::KeyExchangeRecipientNotFound { .. }
        | P::KeyExchangeRecipientKeysUnsettled { .. }
        | P::KeyExchangeProofStale { .. }
        | P::KeyExchangeSameIdentity
        | P::KeyExchangePending { .. }
        | P::KeyExchangeAlreadyEstablished { .. }
        | P::KeyExchangeScanBehind { .. }
        | P::KeyExchangeNotSealed(_)
        | P::KeyExchangeSigningKeyNotHeld { .. }
        | P::KeyExchangeShieldedBalanceNotKnown { .. }
        | P::KeyExchangeKeyNoLongerInForce { .. }
        ) => TaskError::WalletBackend {
            source: Arc::new(other),
        },
    }
}

/// Classify the SDK error a shielded operation failed with through
/// [`TaskError::from`], as the funding mappers do, so an outcome the classifier
/// knows (a result that could not be confirmed, servers that are not ready, a
/// consumed funding lock) reads the same here as when the SDK returns it
/// directly. An error the classifier has no dedicated answer for keeps the
/// generic wallet envelope it had before.
fn map_shielded_sdk_error(sdk_error: dash_sdk::Error) -> TaskError {
    match TaskError::from(sdk_error) {
        TaskError::PlatformRejected { source_error } | TaskError::SdkError { source_error } => {
            TaskError::WalletBackend {
                source: Arc::new(platform_wallet::error::PlatformWalletError::Sdk(
                    *source_error,
                )),
            }
        }
        classified => classified,
    }
}

/// Classify an SDK error via [`TaskError::from`], preferring its richer
/// classification (e.g. `AssetLockOutPointAlreadyConsumed`,
/// `IdentityInsufficientBalance`) when one applies. When the SDK error is an
/// unclassified `StateTransitionBroadcastError` — [`TaskError::from`]'s
/// generic `PlatformRejected` bucket — that carries no funding-operation
/// context, so this unwraps it and hands the underlying error to `on_generic`
/// to build the caller's operation-specific rejection instead (e.g.
/// `IdentityCreateRejected`), preserving the recovery guidance that variant
/// carries (retained funding lock, affected identity, etc.).
fn classify_sdk_error_or(
    sdk_error: dash_sdk::Error,
    on_generic: impl FnOnce(platform_wallet::error::PlatformWalletError) -> TaskError,
) -> TaskError {
    match TaskError::from(sdk_error) {
        TaskError::PlatformRejected { source_error } => on_generic(
            platform_wallet::error::PlatformWalletError::Sdk(*source_error),
        ),
        classified => classified,
    }
}

/// Classify a `PlatformWalletError` returned from
/// `register_identity_with_funding` into a typed `TaskError`. Network /
/// broadcast rejections become `IdentityCreateRejected`; asset-lock
/// finality failures become `AssetLockFinalityTimeout`; input-limit refusals
/// retain their counts and source; remaining failures use `WalletBackend`. SDK errors use the
/// richer `TaskError` classifier before this coarse mapping, falling back to
/// `IdentityCreateRejected` for an unclassified rejection (see
/// [`classify_sdk_error_or`]) so generic broadcast failures still carry
/// registration's funding-lock recovery guidance. Structural match — never
/// parses error strings.
fn map_identity_register_error(e: platform_wallet::error::PlatformWalletError) -> TaskError {
    let e = match e {
        platform_wallet::error::PlatformWalletError::Sdk(sdk_error) => {
            return classify_sdk_error_or(sdk_error, |e| TaskError::IdentityCreateRejected {
                source: Box::new(e),
            });
        }
        // A new lock below the wallet's estimate for these keys, refused before
        // it was built; the same refusal as DET's own pre-check.
        platform_wallet::error::PlatformWalletError::IdentityFundingBelowMinimum {
            funding_duffs,
            minimum_duffs,
        } => {
            return TaskError::AssetLockAmountBelowNetworkFee {
                amount_duffs: funding_duffs,
                minimum_duffs,
            };
        }
        other => other,
    };
    payments::map_asset_lock_refusal_or(e, |e| match identity_op_error_kind(&e) {
        IdentityOpErrorKind::Rejected => TaskError::IdentityCreateRejected {
            source: Box::new(e),
        },
        IdentityOpErrorKind::FinalityTimeout => TaskError::AssetLockFinalityTimeout {
            source: Box::new(e),
        },
        IdentityOpErrorKind::ConfirmationUnknown => TaskError::TransactionConfirmationUnknown {
            // The orchestrator broadcasts its own funding transaction and
            // returns no id, so there is nothing to watch.
            txid: None,
            source: Box::new(e),
        },
        // Registration creates the identity, so it cannot legitimately raise a
        // "not managed" lookup error — fold into the generic envelope.
        IdentityOpErrorKind::NotManaged | IdentityOpErrorKind::Other => TaskError::WalletBackend {
            source: Arc::new(e),
        },
    })
}

/// Same as [`map_identity_register_error`] but for the top-up façade —
/// the `identity_id` is carried into the rejection variant so the user-
/// facing message can reference the affected identity. SDK errors use the
/// richer `TaskError` classifier before the coarse identity-operation
/// mapping, falling back to `IdentityTopUpRejected` (see
/// [`classify_sdk_error_or`]) for an unclassified rejection so the affected
/// identity is not lost.
fn map_identity_top_up_error(
    identity_id: dash_sdk::platform::Identifier,
    e: platform_wallet::error::PlatformWalletError,
) -> TaskError {
    let e = match e {
        platform_wallet::error::PlatformWalletError::Sdk(sdk_error) => {
            return classify_sdk_error_or(sdk_error, |e| TaskError::IdentityTopUpRejected {
                identity_id,
                source: Box::new(e),
            });
        }
        other => other,
    };
    payments::map_asset_lock_refusal_or(e, |e| match identity_op_error_kind(&e) {
        IdentityOpErrorKind::Rejected => TaskError::IdentityTopUpRejected {
            identity_id,
            source: Box::new(e),
        },
        IdentityOpErrorKind::FinalityTimeout => TaskError::AssetLockFinalityTimeout {
            source: Box::new(e),
        },
        IdentityOpErrorKind::NotManaged => TaskError::IdentityNotManaged {
            identity_id,
            source: Box::new(e),
        },
        IdentityOpErrorKind::ConfirmationUnknown => TaskError::TransactionConfirmationUnknown {
            // The orchestrator broadcasts its own funding transaction and
            // returns no id, so there is nothing to watch.
            txid: None,
            source: Box::new(e),
        },
        IdentityOpErrorKind::Other => TaskError::WalletBackend {
            source: Arc::new(e),
        },
    })
}

/// Classify a failed top-up of an identity outside this wallet, as
/// [`map_identity_top_up_error`] does for one it holds, with two differences.
/// The identity is looked up on Platform, not in this wallet, so an unknown one
/// is not "not ready in this wallet". And when the funding transaction
/// `saved` (its outpoint) is still held for the identity, every failure that
/// does not already say not to pay again tells the user to reuse it: a raw
/// network timeout or transport failure after the build must not read as
/// "please retry", which funds the top-up a second time.
fn map_external_top_up_error(
    identity_id: dash_sdk::platform::Identifier,
    error: platform_wallet::error::PlatformWalletError,
    saved: Option<(WalletSeedHash, dash_sdk::dpp::dashcore::OutPoint)>,
) -> TaskError {
    use platform_wallet::error::PlatformWalletError as P;
    match error {
        P::IdentityNotFound(_) => TaskError::IdentityNotFound,
        P::IdentityLookupFailed { source, .. } => {
            classify_sdk_error_or(source, |e| TaskError::WalletBackend {
                source: Arc::new(e),
            })
        }
        error => funding_saved_or(
            identity_id,
            map_identity_top_up_error(identity_id, error),
            saved,
        ),
    }
}

/// The failure of a top-up of `identity_id` from `owner`'s balance (the
/// wallet and the identity's slot in it), as
/// [`TaskError::IdentityTopUpFundingSaved`] when `tracked` still holds the
/// funding transaction it built for the identity: the one a timeout names, or,
/// for a failure naming none, the only one at the slot that can still pay (none
/// was held before the top-up). With several, none is named; with `tracked`
/// unreadable, [`TaskError::IdentityTopUpFundingUnchecked`], unless the failure
/// already says not to pay again or that nothing was sent.
fn own_top_up_failure(
    identity_id: dash_sdk::platform::Identifier,
    error: platform_wallet::error::PlatformWalletError,
    tracked: Result<Vec<platform_wallet::wallet::asset_lock::tracked::TrackedAssetLock>, TaskError>,
    owner: (WalletSeedHash, u32),
    minimum_duffs: Option<u64>,
) -> TaskError {
    let (wallet, slot) = owner;
    let tracked = match tracked {
        Ok(tracked) => tracked,
        Err(source) => {
            let mapped = map_identity_top_up_error(identity_id, error);
            if already_advises_against_funding_again(&mapped) || nothing_was_sent(&mapped) {
                return mapped;
            }
            return TaskError::IdentityTopUpFundingUnchecked {
                identity_id,
                wallet,
                source: Box::new(source),
                top_up_failure: Some(Box::new(mapped)),
            };
        }
    };
    let mut eligible = tracked.iter().filter(|lock| {
        crate::backend_task::error::unresolved_top_up_funding(
            std::slice::from_ref(*lock),
            identity_id,
            Some(slot),
            minimum_duffs,
        )
        .is_some()
    });
    let saved = match &error {
        platform_wallet::error::PlatformWalletError::FinalityTimeout(out_point) => {
            eligible.find(|lock| lock.out_point == *out_point)
        }
        _ => match (eligible.next(), eligible.next()) {
            (Some(only), None) => Some(only),
            _ => None,
        },
    }
    .map(|lock| (wallet, lock.out_point));
    funding_saved_or(
        identity_id,
        map_identity_top_up_error(identity_id, error),
        saved,
    )
}

/// `mapped`, the failure of a top-up of `identity_id`, as
/// [`TaskError::IdentityTopUpFundingSaved`] while its funding transaction
/// `saved` is still held for the identity, unless it already says not to pay
/// again.
fn funding_saved_or(
    identity_id: dash_sdk::platform::Identifier,
    mapped: TaskError,
    saved: Option<(WalletSeedHash, dash_sdk::dpp::dashcore::OutPoint)>,
) -> TaskError {
    match saved {
        Some((wallet, out_point)) if !already_advises_against_funding_again(&mapped) => {
            TaskError::IdentityTopUpFundingSaved {
                identity_id,
                wallet,
                out_point,
                source: Box::new(mapped),
            }
        }
        _ => mapped,
    }
}

/// Whether the user is already told not to fund again, or why the funding in
/// hand cannot be used: the outcome is unknown, the funding is held by another
/// operation, it was already used, or it was saved for no or another identity.
fn already_advises_against_funding_again(error: &TaskError) -> bool {
    matches!(
        error,
        TaskError::PlatformResultUnconfirmed { .. }
            | TaskError::TransactionConfirmationUnknown { .. }
            | TaskError::WalletPaymentFundingLockHeld { .. }
            | TaskError::AssetLockOutPointAlreadyConsumed { .. }
            | TaskError::AssetLockCompletionUnconfirmed { .. }
            | TaskError::AssetLockWithoutIdentity { .. }
            | TaskError::AssetLockForAnotherIdentity { .. }
    )
}

/// Whether the wallet refused the funding transaction before sending it, so
/// the failure left no funds behind to reuse. Holds for a fresh funding only:
/// a resumed one may already be on the network.
fn nothing_was_sent(error: &TaskError) -> bool {
    matches!(
        error,
        TaskError::AssetLockNotSent { .. }
            | TaskError::AssetLockNotSentPermanently { .. }
            | TaskError::WalletPaymentRefusedBeforeDispatch { .. }
            | TaskError::AssetLockTransferTooManyInputs { .. }
            | TaskError::AssetLockFundsAwaitingConfirmation { .. }
    )
}

/// Shape persisted platform-address state into per-wallet warm-start seed data.
///
/// Resolves each upstream wallet id to its DET [`WalletSeedHash`] via `resolve`
/// and derives the `(timestamp, height)` cursor — present only when a prior sync
/// completed (`sync_timestamp > 0`), so a never-synced wallet stays "never
/// synced". Wallets that resolve to no DET seed, or that carry neither owned
/// addresses nor a cursor, are dropped. Pure — no I/O, no upstream types — so it
/// is unit-testable without a persister.
fn platform_warm_start_seed(
    per_wallet: Vec<(WalletId, Vec<PlatformAddressEntry>, u64, u64)>,
    resolve: impl Fn(&WalletId) -> Option<WalletSeedHash>,
) -> PlatformWarmStartSeed {
    per_wallet
        .into_iter()
        .filter_map(|(wallet_id, entries, sync_timestamp, sync_height)| {
            let seed_hash = resolve(&wallet_id)?;
            let cursor = (sync_timestamp > 0).then_some((sync_timestamp, sync_height));
            (!entries.is_empty() || cursor.is_some()).then_some((seed_hash, entries, cursor))
        })
        .collect()
}

/// Map an orchestrated platform-address funding error to a typed `TaskError`.
/// Shares the identity-flow bucketing: an asset-lock finality timeout reuses
/// [`TaskError::AssetLockFinalityTimeout`], a network/broadcast rejection lands
/// in [`TaskError::PlatformAddressFundRejected`], and input-limit refusals retain
/// their counts and source. Remaining failures use [`TaskError::WalletBackend`]. SDK errors use
/// the richer `TaskError` classifier before this coarse mapping, falling back
/// to `PlatformAddressFundRejected` (see [`classify_sdk_error_or`]) for an
/// unclassified rejection so the existing-lock recovery instructions survive.
fn map_platform_address_fund_error(e: platform_wallet::error::PlatformWalletError) -> TaskError {
    let e = match e {
        platform_wallet::error::PlatformWalletError::Sdk(sdk_error) => {
            return classify_sdk_error_or(sdk_error, |e| TaskError::PlatformAddressFundRejected {
                source: Box::new(e),
            });
        }
        other => other,
    };
    payments::map_asset_lock_refusal_or(e, |e| match identity_op_error_kind(&e) {
        IdentityOpErrorKind::Rejected => TaskError::PlatformAddressFundRejected {
            source: Box::new(e),
        },
        IdentityOpErrorKind::FinalityTimeout => TaskError::AssetLockFinalityTimeout {
            source: Box::new(e),
        },
        IdentityOpErrorKind::ConfirmationUnknown => TaskError::TransactionConfirmationUnknown {
            // The orchestrator broadcasts its own funding transaction and
            // returns no id, so there is nothing to watch.
            txid: None,
            source: Box::new(e),
        },
        // Platform-address funding does not consult the identity manager, so a
        // "not managed" classification is not meaningful here — fold into the
        // generic envelope alongside the other preconditions.
        IdentityOpErrorKind::NotManaged | IdentityOpErrorKind::Other => TaskError::WalletBackend {
            source: Arc::new(e),
        },
    })
}

/// Bucket for `PlatformWalletError`s coming out of identity register / top-up.
enum IdentityOpErrorKind {
    /// Network or broadcast rejected the submission (SDK error or asset-lock
    /// transaction broadcast failure).
    Rejected,
    /// Asset-lock proof finalization (IS → CL fallback) failed to produce a
    /// usable proof — IS deadline elapsed, IS expired with no CL fallback, or
    /// the wait helper itself failed.
    FinalityTimeout,
    /// The identity is not registered in the wallet's active set, so a lookup
    /// op (top-up) cannot find it — retrying the same op cannot help; the
    /// identity must be reloaded.
    NotManaged,
    /// The funding transaction's broadcast outcome is ambiguous — it may
    /// already be on the network, so this is neither a rejection nor a finality
    /// timeout, and the caller must not re-submit (the next sync reconciles).
    ConfirmationUnknown,
    /// Anything else — preconditions, wallet state, builder failures.
    Other,
}

/// Map `PlatformWalletError` variants to coarse buckets. Exhaustive on the
/// upstream enum — no `_` arm — so a future variant addition forces a
/// review here instead of silently falling through.
fn identity_op_error_kind(e: &platform_wallet::error::PlatformWalletError) -> IdentityOpErrorKind {
    use platform_wallet::error::PlatformWalletError as P;
    match e {
        // Network / broadcast rejections. A failed token operation carries the
        // SDK rejection that caused it.
        P::Sdk(_) | P::TransactionBroadcast(_) | P::TokenOperationFailed { .. } => {
            IdentityOpErrorKind::Rejected
        }

        // Asset-lock finality failures (IS deadline / IS-expired / CL fallback).
        P::FinalityTimeout(_)
        | P::AssetLockProofWait(_)
        | P::AssetLockExpired(_)
        | P::AssetLockNotChainLocked { .. } => IdentityOpErrorKind::FinalityTimeout,

        // The identity is absent from the wallet's active set — a missing
        // manager registration, not a transient fault.
        P::IdentityNotFound(_) | P::IdentityIndexNotSet(_) => IdentityOpErrorKind::NotManaged,

        // Broadcast was accepted but its execution result is unconfirmed — the
        // op may already be on chain, so it is neither a rejection nor a
        // finality timeout. The upstream contract says the caller must not
        // re-submit (the next sync reconciles), so this must not reach the
        // generic envelope, whose message asks the user to retry.
        P::TransactionBroadcastUnconfirmed(_) | P::PaymentAlreadyDispatched { .. } | P::ShieldedIdentityCreateInputsConsumed { .. } => IdentityOpErrorKind::ConfirmationUnknown,

        // Everything else — preconditions, wallet state, builder errors.
        // Asset-lock refusals never get here: callers classify them first via
        // `payments::map_asset_lock_refusal_or`.
        P::AssetLockTooManyInputs { .. }
        | P::RefusedBeforeDispatch { .. }
        | P::AssetLockFundsAwaitingFinality { .. }
        | P::AssetLockAbandonedBeforeSend { .. }
        | P::AssetLockRecipientUnknown(_)
        | P::AssetLockIdentityRecipientMismatch { .. }
        | P::WalletCreation(_)
        | P::StaleReservation
        | P::InputMidBroadcast { .. }
        | P::AssetLockInputConflict { .. }
        | P::AssetLockInputContested { .. }
        | P::MasternodeListUnavailable
        | P::SeedBindingUnanswered { .. }
        | P::ContactSyncUnreachable { .. }
        | P::WalletNotFound(_)
        | P::WalletAlreadyExists(_)
        | P::IdentityAlreadyExists(_)
        | P::NoPrimaryIdentity
        | P::InvalidIdentityData(_)
        | P::ContactRequestNotFound(_)
        | P::DashpayReceivingAccountAlreadyExists { .. }
        | P::DashpayExternalAccountAlreadyExists { .. }
        | P::AssetLockTransaction(_)
        | P::AssetLockNotTracked(_)
        | P::AssetLockAlreadyConsumed(_)
        | P::AssetLockFundingMismatch { .. }
        | P::TransactionBuild(_)
        | P::CoreInsufficientFunds { .. }
        | P::AssetLockInsufficientFunds { .. }
        | P::NoSpendableInputs { .. }
        | P::AddressSync(_)
        | P::AddressOperation(_)
        | P::OnlyOutputAddressesFunded { .. }
        | P::OnlyDustInputs { .. }
        | P::ChangeBelowMinimumOutput { .. }
        | P::InputSumOverflow
        | P::AddressNotFound(_)
        | P::KeyDerivation(_)
        | P::WalletLocked
        | P::SpvAlreadyRunning
        | P::NoWalletsConfigured
        | P::SpvError(_)
        | P::TokenError(_)
        | P::ShieldedNoUnspentNotes
        | P::ShieldedInsufficientBalance { .. }
        | P::ShieldedBuildError(_)
        | P::ShieldedBroadcastFailed(_)
        | P::ShieldedSyncFailed(_)
        | P::ShieldedTreeUpdateFailed(_)
        | P::NoUsableSigningKey { .. }
        | P::AssetLockFeeAboveCeiling { .. }
        | P::NetworkProtocolVersionUnsupported { .. }
        | P::MasternodeVotingKeyNotInWallet { .. }
        | P::ShieldedPlanChanged { .. }
        | P::ShieldedSpendTooManyNotes { .. }
        | P::ShieldedWithdrawalAmountOutOfRange { .. }
        | P::WithdrawalAmountOutOfRange { .. }
        | P::PlatformAddressStateBusy
        | P::ShieldedStoreError(_)
        | P::ShieldedMerkleWitnessUnavailable(_)
        | P::ShieldedKeyDerivation(_)
        | P::ShieldedNoRecordedAnchor(_)
        | P::ShieldedNotBound
        | P::PersisterLoad(_)
        | P::PersisterStore(_)
        | P::PersisterRestore(_)
        | P::Persistence(_)
        | P::SeedMismatch { .. }
        // Address nonce desync is a precondition/state fault unrelated to
        // identity registration; bucket as Other.
        | P::AddressNonceMismatch { .. }
        // Broadcast was accepted but its execution result is unconfirmed — the
        // op may already be on chain, so it is neither a rejection nor a
        // finality timeout. Bucket as Other; the upstream contract says the
        // caller must not re-submit (the next sync reconciles).
        | P::MasternodeWithdrawalUnconfirmed { .. }
        // Shielded ambiguity is unreachable here — identity funding runs no
        // shielded op. `map_shielded_op_error` routes it where it can occur.
        | P::ShieldedBroadcastUnconfirmed { .. }
        | P::ShieldedSpendUnconfirmed { .. }
        // Shielded debit / recovery outcomes are likewise unreachable from
        // identity register, top-up or address funding.
        | P::ShieldedIdentityDebitPending { .. }
        | P::ShieldedRecoveryCorrupted { .. }
        | P::ShieldedRecoveryKeysRequired { .. }
        // Funding and credit shortfalls, like their `CoreInsufficientFunds`
        // sibling above: the submission never reached Platform.
        | P::CorePooledInsufficientFunds { .. }
        | P::InsufficientIdentityCredits { .. }
        | P::PlatformShieldCapacityExceeded { .. }
        // DPNS / document-trading preconditions. No identity register or
        // top-up reaches them, and none describes a Platform rejection of
        // *this* op.
        | P::DpnsNameNotFound { .. }
        | P::ContestedNameNotTradable { .. }
        | P::DocumentNotForSale { .. }
        | P::DocumentPriceChanged { .. }
        | P::InvalidParameter(_)
        // Message signing is a wallet-local operation with no Platform
        // submission at all.
        | P::MessageSigningAddressInvalid { .. }
        | P::MessageSigningMessageInvalid { .. }
        | P::MessageSigningKeyUnavailable { .. }
        | P::MessageSigningFailed { .. }
        // A gap-limit scan that left probes unanswered means "we do not
        // know", so it is not `NotManaged` (which asserts the identity is
        // absent and must be reloaded); upstream's contract is to retry.
        | P::IdentityDiscoveryIncomplete { .. }
        | P::PersisterFlush(_)
        | P::IdentityBalanceUnavailable(_)
        | P::InvitationNetworkMismatch { .. }
        | P::QuorumNotVerified { .. }
        | P::SpvProcessRestartRequired(_)
        // Variants introduced by the move to Platform `v5.2-dev`. None is raised by
        // an operation this map serves as a Platform rejection or a pending
        // outcome DET can watch, so they take the generic envelope like their
        // siblings above (`AssetLockInsufficientFunds`, `WalletNotFound`,
        // `ShieldedBroadcastUnconfirmed`).
        | P::AccountNotFound(_)
        | P::WalletRemovedBeforeSend(_)
        // Raised only when a shielded funding is resumed; no identity or
        // address-funding flow resumes one.
        | P::AssetLockRecipientMismatch { .. }
        | P::ShieldedBroadcastMaybeDelivered(_)
        | P::DocumentEraseBusy
        | P::DecisionProposalNotFound { .. }
        | P::PreparedPaymentAddressTaken(_)
        | P::PrivateContactPaymentsNotRestored
        | P::PrivateContactRecoveryUnsupported
        | P::PrivateContactRequestNeedsPrivateReply(_)
        | P::PrivateContactRequestPending(_)
        | P::PrivateContactStoreNotRead(_)
        | P::PublicContactRequestUnconfirmed(_)
        // Background sync failed to quiesce — a shutdown fault, unrelated to
        // whether this op reached Platform.
        | P::ShutdownIncomplete(_)
        // Variants introduced by Platform `v5.2-dev` d6556f98. None is a
        // Platform rejection of this op or a pending outcome DET can watch.
        | P::InvitationClaimedByThisWallet { .. }
        | P::InvitationAlreadyClaimed { .. }
        | P::InvitationKeysAlreadyRegistered { .. }
        | P::InvitationNotReady(_)
        | P::DashpayAccountBuild { .. }
        | P::IdentityLookupFailed { .. }
        | P::ContractNotFound { .. }
        | P::DocumentNotFound { .. }
        | P::BalanceHistoryInconsistentHeights { .. }
        | P::ShieldedTipPending
        | P::ShieldedBalanceBusy
        | P::ShieldedTipRecipientMismatch { .. }
        | P::ShieldedSpendNotExecuted { .. }
        | P::ShieldedTooManyNotes { .. }
        | P::ShieldedProtocolVersionMismatch { .. }
        | P::TokenShieldedPoolDisabled { .. }
        | P::TokenConfigurationUnavailable { .. }
        | P::TokenShieldedInsufficientBalance { .. }
        | P::TokenShieldedPoolSpendPending { .. }
        | P::ShieldedOperationInProgress
        // Variants introduced by Platform `v5.2-dev` e6456e49. All are refusals
        // before anything was sent; registration maps the funding minimum
        // itself (`map_identity_register_error`). DET registers only secp256k1
        // keys, so the SDK-version refusal and the key-storing removal do not
        // arise, and it does not mint into a shielded pool.
        | P::IdentityKeysNeedNewerSdkVersion { .. }
        | P::IdentityFundingBelowMinimum { .. }
        | P::WalletRemovedBeforeKeysStored(_)
        | P::TokenMintToPoolNotPermitted { .. }
        // Variants introduced by Platform `v5.2-dev` de5371a3. Each is a
        // refusal before anything was sent that no identity or funding flow of
        // DET raises (a Core send, assigning a recipient to a lock, resuming a
        // top-up to its recorded recipient, an identity update, a shielded
        // token burn), or a rule of protocol 16, of key exchanges or of
        // post-quantum addresses, which DET does not use.
        | P::CoreFundsAwaitingFinality { .. }
        | P::P2pqkhAddressStorageUnsupported
        | P::AssetLockConsumptionUnknown(_)
        | P::AssetLockIdentityNotLoaded { .. }
        | P::IdentityUpdateKeysAlreadyHeld { .. }
        | P::NewIdentityClassicalDashPayKeys { .. }
        | P::TokenBurnFromPoolNotPermitted { .. }
        | P::KeyExchangeNoShieldedFunds { .. }
        | P::KeyExchangeSecretNotReopened { .. }
        | P::KeyExchangeSecretNotYetReopened { .. }
        | P::KeyExchangeNotKept { .. }
        | P::KeyExchangeSigningKeyMissing { .. }
        | P::KeyExchangeRecipientKeyMissing { .. }
        | P::KeyExchangeRecipientNotFound { .. }
        | P::KeyExchangeRecipientKeysUnsettled { .. }
        | P::KeyExchangeProofStale { .. }
        | P::KeyExchangeSameIdentity
        | P::KeyExchangePending { .. }
        | P::KeyExchangeAlreadyEstablished { .. }
        | P::KeyExchangeScanBehind { .. }
        | P::KeyExchangeNotSealed(_)
        | P::KeyExchangeSigningKeyNotHeld { .. }
        | P::KeyExchangeShieldedBalanceNotKnown { .. }
        | P::KeyExchangeKeyNoLongerInForce { .. }
        => IdentityOpErrorKind::Other,
    }
}

/// Withholds the text of `SpvProcessRestartRequired` before the error is
/// logged or kept for banner details.
///
/// Upstream builds that text from a joined SPV task's result (`{result:?}`),
/// so a panic there puts the runtime-formatted panic message in it. Only its
/// length is kept, as the panic hook does; every other variant is unchanged.
fn redact_wallet_error(error: PlatformWalletError) -> PlatformWalletError {
    match error {
        PlatformWalletError::SpvProcessRestartRequired(text) => {
            PlatformWalletError::SpvProcessRestartRequired(format!(
                "<redacted: SPV task failure, may hold a panic message, {} bytes>",
                text.len()
            ))
        }
        other => other,
    }
}

/// Logs a non-clean `pwm.shutdown()` report with every worker's text withheld.
///
/// Upstream fills `Panicked` with the worker's panic message and the SPV
/// entry's `Error` with the `SpvProcessRestartRequired` text, so only the
/// worker, its status and the text length are logged.
fn warn_if_shutdown_unclean(report: &ShutdownReport<WalletWorker>) {
    if !report.all_clean() {
        let report = ShutdownReport {
            per_worker: report
                .per_worker
                .iter()
                .map(|(worker, status)| (*worker, redact_worker_status(status)))
                .collect(),
            detached: report.detached,
            orphan_status: redact_worker_status(&report.orphan_status),
        };
        tracing::warn!(
            ?report,
            "Wallet manager shutdown did not complete cleanly; continuing teardown"
        );
    }
}

/// A worker status with its text replaced by the text's length. Exhaustive,
/// so a new upstream variant must be classified here before it is logged.
fn redact_worker_status(status: &WorkerStatus) -> WorkerStatus {
    let withheld = |text: &str| format!("<redacted: {} bytes>", text.len());
    match status {
        WorkerStatus::Panicked(text) => WorkerStatus::Panicked(withheld(text)),
        WorkerStatus::Error(text) => WorkerStatus::Error(withheld(text)),
        WorkerStatus::Stopped(Some(text)) => WorkerStatus::Stopped(Some(withheld(text))),
        WorkerStatus::Ok
        | WorkerStatus::Stopped(None)
        | WorkerStatus::Timeout
        | WorkerStatus::Detached
        | WorkerStatus::NotRunning => status.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A wallet backend still being built when the app closes stops instead
    /// of finishing, and releases the wallet database it opened.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_build_interrupted_by_exit_stops_and_releases_its_storage() {
        use crate::context::test_support::test_app_context;

        let temp_dir = tempfile::tempdir().expect("tempdir");
        let ctx = test_app_context(temp_dir.path());
        ctx.subtasks.cancellation_token.cancel();
        let (tx, _rx) = tokio::sync::mpsc::channel::<TaskResult>(32);
        let sender = SenderAsync::new(tx, ctx.egui_ctx().clone());

        let error = ctx
            .ensure_wallet_backend(sender)
            .await
            .expect_err("closing the app stops the build");
        assert!(
            matches!(error, TaskError::TaskManagerShuttingDown),
            "unexpected error: {error:?}"
        );
        assert!(ctx.wallet_backend().is_err(), "nothing was wired");
        assert_eq!(
            ctx.test_wallet_backend_hooks
                .bounded_shutdowns
                .load(std::sync::atomic::Ordering::Relaxed),
            1,
            "the built manager went through the upstream shutdown"
        );
        platform_compatibility::open(SqlitePersisterConfig::new(wallet_database_path(
            ctx.data_dir(),
            ctx.network,
        )))
        .expect("the stopped build released the wallet database");
    }

    /// The same holds when the app closes while the build is initializing:
    /// it stops there, its manager goes through the upstream shutdown, and
    /// the wallet database is released.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_build_interrupted_mid_initialization_stops_and_shuts_down() {
        use crate::context::test_support::test_app_context;
        use std::time::Duration;

        let temp_dir = tempfile::tempdir().expect("tempdir");
        let ctx = test_app_context(temp_dir.path());
        let reached = Arc::new(tokio::sync::Notify::new());
        *ctx.test_wallet_backend_hooks
            .pause_initialization
            .lock()
            .expect("hooks lock") = Some(Arc::clone(&reached));
        let (tx, _rx) = tokio::sync::mpsc::channel::<TaskResult>(32);
        let sender = SenderAsync::new(tx, ctx.egui_ctx().clone());

        let mut build = Box::pin(ctx.ensure_wallet_backend(sender));
        tokio::time::timeout(Duration::from_secs(10), async {
            tokio::select! {
                _ = build.as_mut() => panic!("the build finished instead of pausing"),
                () = reached.notified() => {}
            }
        })
        .await
        .expect("the build reaches its initialization");

        ctx.subtasks.cancellation_token.cancel();
        let error = tokio::time::timeout(Duration::from_secs(10), build)
            .await
            .expect("closing the app stops the paused build")
            .expect_err("a stopped build reports the exit");
        assert!(
            matches!(error, TaskError::TaskManagerShuttingDown),
            "unexpected error: {error:?}"
        );
        assert!(ctx.wallet_backend().is_err(), "nothing was wired");
        assert_eq!(
            ctx.test_wallet_backend_hooks
                .bounded_shutdowns
                .load(std::sync::atomic::Ordering::Relaxed),
            1,
            "the built manager went through the upstream shutdown"
        );
        platform_compatibility::open(SqlitePersisterConfig::new(wallet_database_path(
            ctx.data_dir(),
            ctx.network,
        )))
        .expect("the stopped build released the wallet database");
    }

    #[test]
    fn upstream_asset_lock_input_limit_preserves_counts_source_and_restart_guidance() {
        use platform_wallet::error::PlatformWalletError as P;
        use std::error::Error;

        let identity_id = dash_sdk::platform::Identifier::from([1; 32]);
        let error = || P::AssetLockTooManyInputs {
            resumed: false,
            count: 101,
            max: 100,
        };
        for mapped in [
            payments::map_asset_lock_error(error()),
            payments::map_core_broadcast_error(None, error()),
            map_identity_register_error(error()),
            map_identity_top_up_error(identity_id, error()),
            map_platform_address_fund_error(error()),
            map_shielded_op_error(error()),
        ] {
            assert!(matches!(
                &mapped,
                TaskError::AssetLockTransferTooManyInputs {
                    count: 101,
                    max: 100,
                    ..
                }
            ));
            let message = mapped.to_string();
            assert!(
                message.contains("101") && message.contains("100"),
                "{message}"
            );
            assert!(
                message.contains("could not be sent or resumed"),
                "{message}"
            );
            assert!(message.contains("start a new transfer"), "{message}");
            assert!(
                message.contains("check whether the transfer completed"),
                "{message}"
            );
            assert!(!message.contains("Try again"), "{message}");
            assert!(matches!(
                mapped
                    .source()
                    .and_then(|source| source.downcast_ref::<Box<P>>())
                    .map(Box::as_ref),
                Some(P::AssetLockTooManyInputs {
                    resumed: false,
                    count: 101,
                    max: 100
                })
            ));
        }
    }

    /// Upstream refuses a lock only coins awaiting finality could fund.
    /// Every operation that builds a lock says how much is waiting and to
    /// wait for it, not the generic envelope's "retry in a moment".
    #[test]
    fn upstream_funds_awaiting_finality_says_to_wait_for_confirmation() {
        use platform_wallet::error::PlatformWalletError as P;

        let identity_id = dash_sdk::platform::Identifier::from([1; 32]);
        let error = || P::AssetLockFundsAwaitingFinality { waiting: 250_000 };
        for mapped in [
            payments::map_asset_lock_error(error()),
            map_identity_register_error(error()),
            map_identity_top_up_error(identity_id, error()),
            map_platform_address_fund_error(error()),
            map_shielded_op_error(error()),
        ] {
            let TaskError::AssetLockFundsAwaitingConfirmation {
                waiting: 250_000,
                source: Some(source),
            } = &mapped
            else {
                panic!("expected AssetLockFundsAwaitingConfirmation with its source: {mapped:?}");
            };
            assert!(
                matches!(
                    source.as_ref(),
                    P::AssetLockFundsAwaitingFinality { waiting: 250_000 }
                ),
                "the wallet's refusal stays in the error chain: {source:?}"
            );
            assert_eq!(
                mapped.to_string(),
                "This amount would use 0.0025 DASH of your funds that are still waiting to be confirmed. Wait a few minutes for the confirmation, then try again."
            );
        }
    }

    /// The asset-lock refusals new in this Platform revision keep their source
    /// and tell the user what happened and what to do, in every flow that
    /// builds or resumes a lock, instead of the generic envelope's "retry".
    #[test]
    fn upstream_asset_lock_refusals_are_typed_for_every_lock_flow() {
        use platform_wallet::error::PlatformWalletError as P;

        let identity_id = dash_sdk::platform::Identifier::from([1; 32]);
        let out_point = dash_sdk::dpp::dashcore::OutPoint::null();
        let not_sent = || P::AssetLockAbandonedBeforeSend {
            out_point,
            reason: "store refused the row".to_string(),
            retryable: true,
        };
        let no_identity = || P::AssetLockRecipientUnknown(out_point);
        let other_identity = || P::AssetLockIdentityRecipientMismatch {
            out_point,
            recorded: dash_sdk::platform::Identifier::from([2; 32]),
            requested: identity_id,
        };
        type Check = fn(&TaskError) -> bool;
        let cases: [(&dyn Fn() -> P, Check, &str); 3] = [
            (
                &not_sent,
                |e| matches!(e, TaskError::AssetLockNotSent { .. }),
                "Your wallet could not save this funding transaction, so nothing was sent and your funds are unchanged. Wait a moment, then try again; if it keeps failing, restart the app.",
            ),
            (
                &no_identity,
                |e| matches!(e, TaskError::AssetLockWithoutIdentity { .. }),
                "This saved funding transaction does not say which identity it was meant for, so it cannot be used for this top-up. Fund the top-up from your wallet balance instead; the saved funding stays in your wallet.",
            ),
            (
                &other_identity,
                |e| matches!(e, TaskError::AssetLockForAnotherIdentity { .. }),
                "This saved funding transaction was prepared for a different identity or purpose, so it cannot be used for this top-up. Choose a different one, or fund the top-up from your wallet balance instead.",
            ),
        ];
        for (error, is_expected, text) in cases {
            for mapped in [
                payments::map_asset_lock_error(error()),
                map_identity_register_error(error()),
                map_identity_top_up_error(identity_id, error()),
                map_platform_address_fund_error(error()),
            ] {
                assert!(is_expected(&mapped), "{mapped:?}");
                assert_eq!(mapped.to_string(), text);
                assert!(
                    std::error::Error::source(&mapped).is_some(),
                    "the wallet's refusal stays in the error chain: {mapped:?}"
                );
            }
        }
        // A shielded funding builds a lock too, so a lock that was never sent
        // is reported the same way there.
        assert!(matches!(
            map_shielded_op_error(not_sent()),
            TaskError::AssetLockNotSent { .. }
        ));
    }

    /// A lock the wallet gave up for good says so: retrying cannot help, so the
    /// advice is to choose another funding source, in every lock flow.
    #[test]
    fn a_permanently_abandoned_asset_lock_does_not_advise_trying_again() {
        use platform_wallet::error::PlatformWalletError as P;

        let identity_id = dash_sdk::platform::Identifier::from([1; 32]);
        let abandoned = |retryable| P::AssetLockAbandonedBeforeSend {
            out_point: dash_sdk::dpp::dashcore::OutPoint::null(),
            reason: "store refused the row".to_string(),
            retryable,
        };
        for mapped in [
            payments::map_asset_lock_error(abandoned(false)),
            map_identity_register_error(abandoned(false)),
            map_identity_top_up_error(identity_id, abandoned(false)),
            map_external_top_up_error(identity_id, abandoned(false), None),
            map_platform_address_fund_error(abandoned(false)),
            map_shielded_op_error(abandoned(false)),
        ] {
            assert!(
                matches!(mapped, TaskError::AssetLockNotSentPermanently { .. }),
                "{mapped:?}"
            );
            assert_eq!(
                mapped.to_string(),
                "Your wallet could not save this funding transaction, so nothing was sent and your funds are unchanged. Trying again will not help. Choose a different way to fund this."
            );
            assert!(std::error::Error::source(&mapped).is_some(), "{mapped:?}");
        }
        assert!(matches!(
            payments::map_asset_lock_error(abandoned(true)),
            TaskError::AssetLockNotSent { .. }
        ));
    }

    /// A top-up of an identity outside this wallet tells the user its funding
    /// is saved whenever the wallet still holds it and the failure does not
    /// already say not to pay again, including a raw network failure after the
    /// build; an unknown identity is not "not ready in this wallet".
    #[test]
    fn an_external_top_up_failure_reports_saved_funding_whenever_it_is_kept() {
        use dash_sdk::dapi_client::DapiClientError;
        use dash_sdk::dapi_client::transport::TransportError;
        use platform_wallet::error::PlatformWalletError as P;

        let identity_id = dash_sdk::platform::Identifier::from([1; 32]);
        let out_point = dash_sdk::dpp::dashcore::OutPoint::new(
            dash_sdk::dpp::dashcore::Txid::from_byte_array([9; 32]),
            1,
        );
        let refused = || P::TransactionBroadcast("rejected".to_string());
        let unreachable = || {
            P::Sdk(dash_sdk::Error::DapiClientError(
                DapiClientError::Transport(TransportError::Grpc(
                    dash_sdk::dapi_grpc::tonic::Status::unavailable("connection refused"),
                )),
            ))
        };
        let finality_timeout = || P::FinalityTimeout(out_point);

        // Held and tracked: every failure that is not already a no-repay
        // advice is reported as saved, with the outpoint kept.
        for error in [refused(), unreachable(), finality_timeout()] {
            let saved = map_external_top_up_error(identity_id, error, Some(([3; 32], out_point)));
            assert!(
                matches!(&saved, TaskError::IdentityTopUpFundingSaved { identity_id: got, wallet, out_point: kept, .. }
                    if *got == identity_id && *kept == out_point && *wallet == [3; 32]),
                "{saved:?}"
            );
            assert!(saved.to_string().contains("Do not pay again"), "{saved}");
            assert!(std::error::Error::source(&saved).is_some());
        }

        // Not held (released after a refused broadcast): the plain rejection.
        let released = map_external_top_up_error(identity_id, refused(), None);
        assert!(
            matches!(released, TaskError::IdentityTopUpRejected { .. }),
            "{released:?}"
        );

        // Outcomes that already say not to pay again, or why the funding in
        // hand cannot be used, keep their own text.
        for unconfirmed in unconfirmed_platform_results() {
            let mapped =
                map_external_top_up_error(identity_id, unconfirmed, Some(([3; 32], out_point)));
            assert!(
                matches!(mapped, TaskError::PlatformResultUnconfirmed { .. }),
                "{mapped:?}"
            );
        }
        let no_recipient = map_external_top_up_error(
            identity_id,
            P::AssetLockRecipientUnknown(out_point),
            Some(([3; 32], out_point)),
        );
        assert!(
            matches!(no_recipient, TaskError::AssetLockWithoutIdentity { .. }),
            "{no_recipient:?}"
        );

        let unknown = map_external_top_up_error(
            identity_id,
            P::IdentityNotFound(identity_id),
            Some(([3; 32], out_point)),
        );
        assert!(
            matches!(unknown, TaskError::IdentityNotFound),
            "{unknown:?}"
        );
    }

    /// The wallet reporting a funding transaction as already used does not say
    /// the operation completed: every lock flow tells the user to check the
    /// balance, never to retry.
    #[test]
    fn an_already_used_asset_lock_asks_to_check_the_balance_in_every_lock_flow() {
        use platform_wallet::error::PlatformWalletError as P;

        let identity_id = dash_sdk::platform::Identifier::from([1; 32]);
        let used = || P::AssetLockAlreadyConsumed(dash_sdk::dpp::dashcore::OutPoint::null());
        for mapped in [
            payments::map_asset_lock_error(used()),
            map_identity_register_error(used()),
            map_identity_top_up_error(identity_id, used()),
            map_external_top_up_error(identity_id, used(), None),
            map_platform_address_fund_error(used()),
            map_shielded_op_error(used()),
        ] {
            assert!(
                matches!(mapped, TaskError::AssetLockCompletionUnconfirmed { .. }),
                "{mapped:?}"
            );
            let text = mapped.to_string();
            assert!(text.contains("Check the balance"), "{text}");
            assert!(!text.contains("retry"), "{text}");
            assert!(std::error::Error::source(&mapped).is_some(), "{mapped:?}");
        }
    }

    /// DET never assigns a recipient to a lock or resumes a top-up to its
    /// recorded one, and never uses key exchanges: those upstream errors take
    /// the generic envelope in every mapper, which keeps the source.
    #[test]
    fn upstream_errors_of_unused_wallet_features_take_the_generic_envelope() {
        use platform_wallet::error::PlatformWalletError as P;

        let identity_id = dash_sdk::platform::Identifier::from([1; 32]);
        let out_point = dash_sdk::dpp::dashcore::OutPoint::null();
        let errors: [&dyn Fn() -> P; 5] = [
            &|| P::AssetLockConsumptionUnknown(out_point),
            &|| P::AssetLockIdentityNotLoaded {
                out_point,
                identity_index: 3,
            },
            &|| P::KeyExchangePending {
                recipient: identity_id,
            },
            &|| P::KeyExchangeSameIdentity,
            &|| P::KeyExchangeScanBehind { entries_left: 9 },
        ];
        for error in errors {
            for mapped in [
                payments::map_asset_lock_error(error()),
                map_identity_register_error(error()),
                map_identity_top_up_error(identity_id, error()),
                map_platform_address_fund_error(error()),
                map_shielded_op_error(error()),
            ] {
                assert!(
                    matches!(mapped, TaskError::WalletBackend { .. }),
                    "{mapped:?}"
                );
            }
        }
    }

    #[test]
    fn unclean_shutdown_report_is_logged_without_worker_text() {
        let planted_marker = "planted-marker-7f3a9c0e";
        let report = ShutdownReport {
            per_worker: [
                (
                    WalletWorker::Spv,
                    WorkerStatus::Error(format!("restart required: {planted_marker}")),
                ),
                (
                    WalletWorker::IdentitySync,
                    WorkerStatus::Panicked(format!("seed {planted_marker}")),
                ),
                (WalletWorker::ShieldedSync, WorkerStatus::Timeout),
            ]
            .into_iter()
            .collect(),
            detached: 1,
            orphan_status: WorkerStatus::Stopped(Some(planted_marker.to_owned())),
        };
        let log = crate::test_support::CapturedLog::start();
        warn_if_shutdown_unclean(&report);
        let text = log.text();

        assert!(!text.contains(planted_marker), "{text}");
        for kept in ["Spv", "IdentitySync", "Panicked", "Timeout", "detached: 1"] {
            assert!(text.contains(kept), "the report must keep {kept}:\n{text}");
        }
        let panicked_field = format!("<redacted: {} bytes>", "seed ".len() + planted_marker.len());
        assert!(text.contains(&panicked_field), "{text}");
    }

    #[test]
    fn redact_wallet_error_withholds_a_joined_spv_task_panic_message() {
        let planted_marker = "planted-marker-7f3a9c0e";
        let text = format!(
            "SPV teardown task failed: Err(JoinError::Panic(Id(7), \"seed {planted_marker}\", ..))"
        );
        let redacted =
            redact_wallet_error(PlatformWalletError::SpvProcessRestartRequired(text.clone()));
        let shown = format!("{redacted:?} {redacted}");
        assert!(!shown.contains(planted_marker), "{shown}");
        assert!(
            matches!(redacted, PlatformWalletError::SpvProcessRestartRequired(_)),
            "the variant must survive: {shown}"
        );
        assert!(shown.contains(&format!("{} bytes", text.len())), "{shown}");

        let other = redact_wallet_error(PlatformWalletError::SpvError("peer lost".to_owned()));
        assert!(format!("{other:?}").contains("peer lost"));
    }

    fn already_consumed_wallet_error() -> platform_wallet::error::PlatformWalletError {
        use dash_sdk::dpp::consensus::basic::identity::IdentityAssetLockTransactionOutPointAlreadyConsumedError;
        let consensus = dash_sdk::dpp::consensus::ConsensusError::from(
            IdentityAssetLockTransactionOutPointAlreadyConsumedError::new(
                dash_sdk::dpp::dashcore::Txid::from_byte_array([0u8; 32]),
                0,
            ),
        );
        let broadcast_error = dash_sdk::error::StateTransitionBroadcastError {
            code: 40000,
            message: "already consumed".to_string(),
            cause: Some(consensus),
        };
        platform_wallet::error::PlatformWalletError::Sdk(
            dash_sdk::Error::StateTransitionBroadcastError(broadcast_error),
        )
    }

    /// A broadcast rejection whose consensus cause has no dedicated
    /// `TaskError` classification — [`TaskError::from`] buckets this as the
    /// generic `PlatformRejected`, which is exactly the case
    /// [`classify_sdk_error_or`] must unwrap and hand back to the caller's
    /// funding-operation-specific envelope.
    fn unmapped_broadcast_rejection_wallet_error() -> platform_wallet::error::PlatformWalletError {
        use dash_sdk::dpp::consensus::basic::UnsupportedVersionError;
        let consensus =
            dash_sdk::dpp::consensus::ConsensusError::from(UnsupportedVersionError::new(1, 2, 3));
        let broadcast_error = dash_sdk::error::StateTransitionBroadcastError {
            code: 40001,
            message: "unsupported version".to_string(),
            cause: Some(consensus),
        };
        platform_wallet::error::PlatformWalletError::Sdk(
            dash_sdk::Error::StateTransitionBroadcastError(broadcast_error),
        )
    }

    /// Upstream's two refusals of a shielded clear come before it clears
    /// anything, so they are told apart from a reset that failed part-way.
    #[test]
    fn shielded_clear_refusals_are_busy_and_other_failures_are_not() {
        let path = std::path::PathBuf::from("det-testnet-shielded.sqlite");
        for refusal in [
            PlatformWalletError::ShieldedOperationInProgress,
            PlatformWalletError::ShutdownIncomplete("shielded sync pass did not drain".into()),
        ] {
            assert!(matches!(
                shielded_clear_error(refusal, path.clone()),
                TaskError::WalletDataClearShieldedBusy { .. }
            ));
        }
        assert!(matches!(
            shielded_clear_error(
                PlatformWalletError::ShieldedStoreError("reset_commitment_tree failed".into()),
                path,
            ),
            TaskError::WalletDataClearShieldedResetFailed { .. }
        ));
    }

    /// Covers the managed-state seam after contact xpub derivation, including generation gating.
    /// Wallet resolution and manager-lock wiring still require backend-e2e infrastructure.
    #[test]
    fn contact_registration_counts_only_new_keys() {
        use dash_sdk::dpp::key_wallet::account::AccountType;
        use dash_sdk::dpp::key_wallet::account::account_collection::DashpayAccountKey;
        use dash_sdk::dpp::key_wallet::wallet::Wallet as UpstreamWallet;
        use dash_sdk::dpp::key_wallet::wallet::initialization::WalletAccountCreationOptions;
        use dash_sdk::dpp::key_wallet::wallet::managed_wallet_info::ManagedWalletInfo;
        use dash_sdk::dpp::key_wallet::wallet::managed_wallet_info::wallet_info_interface::WalletInfoInterface;

        let network = Network::Testnet;
        let wallet = UpstreamWallet::from_seed_bytes(
            crate::test_support::keys::seed(),
            network,
            WalletAccountCreationOptions::Default,
        )
        .expect("build seeded wallet");
        let contact_account = |friend_identity_id| {
            let account_type = AccountType::DashpayReceivingFunds {
                index: ChildIndex::ZERO,
                user_identity_id: [1u8; 32],
                friend_identity_id,
            };
            let path = account_type.derivation_path(network);
            let account_xpub = wallet
                .derive_extended_public_key(&path)
                .expect("derive contact account xpub");
            (account_type, account_xpub)
        };
        let first_contact = contact_account([2u8; 32]);
        let second_contact = contact_account([3u8; 32]);
        let first_key = DashpayAccountKey {
            index: ChildIndex::ZERO,
            user_identity_id: [1u8; 32],
            friend_identity_id: [2u8; 32],
        };
        let second_key = DashpayAccountKey {
            index: ChildIndex::ZERO,
            user_identity_id: [1u8; 32],
            friend_identity_id: [3u8; 32],
        };
        let mut info = ManagedWalletInfo::new(network, wallet.wallet_id);
        info.update_synced_height(500);
        let contact_keys = |info: &ManagedWalletInfo| {
            info.accounts
                .dashpay_receival_accounts
                .keys()
                .copied()
                .collect::<Vec<_>>()
        };

        assert_eq!(
            register_contact_accounts_in_managed_wallet(&mut info, [first_contact]),
            1
        );
        assert_eq!(info.account_generation(), 1);
        assert_eq!(info.synced_height(), 0);
        assert_eq!(contact_keys(&info), [first_key]);

        assert_eq!(
            register_contact_accounts_in_managed_wallet(&mut info, [first_contact]),
            0
        );
        assert_eq!(info.account_generation(), 1);
        assert_eq!(info.synced_height(), 0);
        assert_eq!(contact_keys(&info), [first_key]);

        assert_eq!(
            register_contact_accounts_in_managed_wallet(&mut info, [first_contact, second_contact]),
            1
        );
        assert_eq!(info.account_generation(), 2);
        assert_eq!(contact_keys(&info), [first_key, second_key]);
    }

    /// The durable wallet databases are siblings of `det-app.sqlite` in the
    /// data directory — never inside the disposable `spv/<network>/` chain
    /// cache, which a user (or a cache-clearing feature) may delete.
    #[test]
    fn wallet_databases_live_outside_the_disposable_spv_cache() {
        let data_dir = Path::new("/app-data");

        assert_eq!(
            wallet_database_path(data_dir, Network::Testnet),
            data_dir.join("det-testnet.sqlite")
        );
        assert_eq!(
            shielded_database_path(data_dir, Network::Testnet),
            data_dir.join("det-testnet-shielded.sqlite")
        );
        assert_eq!(
            wallet_database_path(data_dir, Network::Mainnet),
            data_dir.join("det-mainnet.sqlite")
        );

        let spv_dir = data_dir.join("spv");
        for path in [
            wallet_database_path(data_dir, Network::Testnet),
            shielded_database_path(data_dir, Network::Testnet),
        ] {
            assert!(
                !path.starts_with(&spv_dir),
                "{} must not live under the disposable SPV cache",
                path.display()
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn spv_storage_directory_ancestors_are_owner_only() {
        use std::os::unix::fs::PermissionsExt;

        let app_data = tempfile::tempdir().expect("app data tempdir");
        crate::app_dir::ensure_data_dir_exists(app_data.path()).expect("secure app data dir");

        let network_dir = WalletBackend::resolve_spv_storage_dir(app_data.path(), Network::Testnet)
            .expect("resolve SPV storage dir");

        for dir in [app_data.path().join("spv"), network_dir] {
            let mode = std::fs::metadata(&dir)
                .expect("read storage dir metadata")
                .permissions()
                .mode();
            assert_eq!(mode & 0o077, 0, "{} must be owner-only", dir.display());
        }
    }

    #[tokio::test]
    async fn token_snapshot_read_refuses_stop_during_read() {
        let admission = TokenSyncAdmission::default();
        let admitted = admission.current();
        let result = read_token_snapshot_if_admitted(&admission, admitted, async {
            admission.close();
            admission.reopen();
            42
        })
        .await;
        assert_eq!(result, Err(TokenBalanceSyncError::SyncStopped));
    }

    /// A refresh that meets upstream's own pass, before or right after its
    /// call, waits for that pass and then runs one that sees its watch lists.
    #[tokio::test]
    async fn token_balance_sync_waits_out_a_running_upstream_pass() {
        let mut busy = [true, false].into_iter();
        let sync_calls = std::cell::Cell::new(0);
        let outcome = run_token_balance_sync_if_idle(
            || busy.next().unwrap_or(false),
            || async {},
            || async {
                sync_calls.set(sync_calls.get() + 1);
                sync_calls.get() == 2
            },
            |ran| *ran,
            &TokenSyncAdmission::default(),
            UPSTREAM_PASS_WAIT_LIMIT,
        )
        .await;
        assert_eq!(outcome, Ok(((), true)));
        assert_eq!(sync_calls.get(), 2);
    }

    #[tokio::test]
    async fn creator_refresh_retries_a_skipped_pass_even_when_upstream_looks_idle() {
        let sync_calls = std::cell::Cell::new(0);
        let outcome = run_token_balance_sync_if_idle(
            || false,
            || std::future::ready(sync_calls.get()),
            || {
                let calls = sync_calls.get() + 1;
                sync_calls.set(calls);
                std::future::ready(calls == 2)
            },
            |pass_ran| *pass_ran,
            &TokenSyncAdmission::default(),
            UPSTREAM_PASS_WAIT_LIMIT,
        )
        .await;
        assert_eq!(outcome, Ok((1, true)));
        assert_eq!(sync_calls.get(), 2);
    }

    /// A disconnect that closes upstream's gate during the call skips the
    /// pass; the refresh must fail rather than publish old balances.
    #[tokio::test]
    async fn token_balance_sync_fails_when_a_disconnect_skips_the_pass() {
        let admission = TokenSyncAdmission::default();
        let outcome = run_token_balance_sync_if_idle(
            || false,
            || async {},
            || {
                admission.close();
                admission.reopen();
                std::future::ready(())
            },
            |_| true,
            &admission,
            UPSTREAM_PASS_WAIT_LIMIT,
        )
        .await;
        assert_eq!(outcome, Err(TokenBalanceSyncError::SyncStopped));
    }

    /// A stop that left identity sync closed fails every later refresh.
    #[tokio::test]
    async fn token_balance_sync_fails_while_sync_is_stopped() {
        let sync_called = std::cell::Cell::new(false);
        let admission = TokenSyncAdmission::default();
        admission.close();
        let outcome = run_token_balance_sync_if_idle(
            || false,
            || async {},
            || async { sync_called.set(true) },
            |_| true,
            &admission,
            UPSTREAM_PASS_WAIT_LIMIT,
        )
        .await;
        assert_eq!(outcome, Err(TokenBalanceSyncError::SyncStopped));
        assert!(!sync_called.get());
    }

    /// A disconnect during the wait for upstream's pass ends the refresh
    /// before it runs a pass of its own.
    #[tokio::test]
    async fn the_wait_for_upstream_ends_when_a_stop_closes_token_sync() {
        let admission = TokenSyncAdmission::default();
        let polls = std::cell::Cell::new(0);
        let pass_ran = std::cell::Cell::new(false);
        let waited = run_token_balance_sync_if_idle(
            || {
                polls.set(polls.get() + 1);
                if polls.get() == 3 {
                    admission.close();
                }
                true
            },
            || async {},
            || async { pass_ran.set(true) },
            |_| true,
            &admission,
            UPSTREAM_PASS_WAIT_LIMIT,
        );
        let outcome = tokio::time::timeout(std::time::Duration::from_secs(5), waited)
            .await
            .expect("the wait ends");
        assert_eq!(outcome, Err(TokenBalanceSyncError::SyncStopped));
        assert!(!pass_ran.get());
    }

    /// A stop while the baseline is read
    /// ends the refresh before upstream's pass runs.
    #[tokio::test]
    async fn a_stop_during_the_baseline_read_runs_no_pass() {
        let admission = TokenSyncAdmission::default();
        let sync_called = std::cell::Cell::new(false);
        let outcome = run_token_balance_sync_if_idle(
            || false,
            || {
                admission.close();
                std::future::ready(())
            },
            || async { sync_called.set(true) },
            |_| true,
            &admission,
            UPSTREAM_PASS_WAIT_LIMIT,
        )
        .await;
        assert_eq!(outcome, Err(TokenBalanceSyncError::SyncStopped));
        assert!(!sync_called.get());
    }

    /// The wait for upstream's pass has its own limit, so an abandoned
    /// refresh stops polling.
    #[tokio::test]
    async fn the_wait_for_upstream_gives_up_at_its_limit() {
        let admission = TokenSyncAdmission::default();
        let waited = run_token_balance_sync_if_idle(
            || true,
            || async {},
            || async {},
            |_| true,
            &admission,
            std::time::Duration::from_millis(300),
        );
        let outcome = tokio::time::timeout(std::time::Duration::from_secs(5), waited)
            .await
            .expect("the wait ends");
        assert_eq!(
            outcome,
            Err(TokenBalanceSyncError::UpstreamPassStillRunning)
        );
    }

    /// A stop whose identity sync drained only later reopens token reads on
    /// the first read after that, unless a later stop closed them again.
    #[test]
    fn a_deferred_reopen_waits_for_the_drain_and_yields_to_a_later_stop() {
        let admission = TokenSyncAdmission::default();
        admission.close();
        admission.defer_reopen();
        admission.reopen_if_deferred(false);
        assert_eq!(admission.current() & 1, 1, "still draining");
        admission.reopen_if_deferred(true);
        assert_eq!(admission.current() & 1, 0, "drained");
        admission.close();
        admission.defer_reopen();
        admission.close();
        admission.reopen_if_deferred(true);
        assert_eq!(admission.current() & 1, 1, "a later stop wins");
    }

    /// After a disconnect that did not drain, a reconnected session reads
    /// token balances again once identity sync is idle.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn token_reads_reopen_after_a_disconnect_that_did_not_drain() {
        let directory = tempfile::tempdir().expect("app data directory");
        let ctx = crate::context::test_support::test_app_context_for_network(
            directory.path(),
            Network::Regtest,
        );
        let (tx, _rx) = tokio::sync::mpsc::channel(64);
        ctx.ensure_wallet_backend(SenderAsync::new(tx, ctx.egui_ctx().clone()))
            .await
            .expect("wallet backend");
        let backend = ctx.wallet_backend().expect("wired wallet backend");
        backend.inner.token_sync_admission.close();
        backend.inner.token_sync_admission.defer_reopen();
        backend.mark_started_for_test();
        backend.mark_quorum_keys_ready_for_test();
        let admitted = backend.admit_token_balance_read();
        backend.shutdown().await;
        assert_eq!(admitted, Ok(()));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn manual_refresh_retries_when_upstream_skips_an_idle_pass() {
        let directory = tempfile::tempdir().unwrap();
        let ctx = crate::context::test_support::wired_test_app_context(directory.path()).await;
        let backend = ctx.wallet_backend().unwrap();
        // A closed upstream gate deterministically returns the same skipped
        // summary as losing the slot to a pass that finishes before we check.
        assert!(backend.inner.pwm.shutdown().await.all_clean());
        let sync = backend.inner.pwm.identity_sync();
        assert!(!sync.sync_now().await.pass_ran());
        assert!(!sync.is_syncing());
        let refresh = backend.sync_token_balances_now(Vec::new(), None);
        tokio::pin!(refresh);
        let early = tokio::time::timeout(UPSTREAM_PASS_POLL * 2, &mut refresh).await;
        assert!(
            early.is_err(),
            "a skipped pass completed the refresh: {early:?}"
        );
        backend.inner.token_sync_admission.close();
        assert_eq!(refresh.await, Err(TokenBalanceSyncError::SyncStopped));
    }

    /// A drained disconnect reopens refreshes; after shutdown sealed upstream
    /// identity sync, a later disconnect must not reopen them.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stops_close_token_balance_refreshes_and_shutdown_keeps_them_closed() {
        let directory = tempfile::tempdir().expect("app data directory");
        let ctx = crate::context::test_support::test_app_context_for_network(
            directory.path(),
            Network::Regtest,
        );
        let (tx, _rx) = tokio::sync::mpsc::channel(64);
        ctx.ensure_wallet_backend(SenderAsync::new(tx, ctx.egui_ctx().clone()))
            .await
            .expect("wallet backend");
        let backend = ctx.wallet_backend().expect("wired wallet backend");
        let refresh = || backend.sync_token_balances_now(Vec::new(), None);
        let admission = &backend.inner.token_sync_admission;

        let opened = admission.current();
        backend.stop_in_place().await;
        assert_eq!(admission.current(), opened + 2, "a drained stop reopens");
        assert!(refresh().await.is_ok());

        backend.shutdown().await;
        assert_eq!(admission.current() & 1, 1, "shutdown closes");
        backend.stop_in_place().await;
        assert!(matches!(
            refresh().await,
            Err(TokenBalanceSyncError::SyncStopped)
        ));
    }

    /// A completed start flight remains current, so repeated calls reuse its
    /// result instead of spawning another SPV run loop.
    #[test]
    fn start_latch_reuses_completed_flight() {
        let latch = StartLatch::default();
        assert!(!latch.is_started(), "fresh latch must not be started");

        let first = latch.flight();
        first.begun.store(true, Ordering::SeqCst);
        first.outcome.set(Ok(())).expect("set flight outcome");

        let repeated = latch.flight();
        assert!(Arc::ptr_eq(&first, &repeated));
        assert!(matches!(repeated.outcome.get(), Some(Ok(()))));
        assert!(latch.is_started());
    }

    /// Restart-in-place replaces the completed flight, and a stale failed
    /// flight cannot reset the replacement.
    #[test]
    fn start_latch_reset_allows_restart() {
        let latch = StartLatch::default();
        let first = latch.flight();
        first.begun.store(true, Ordering::SeqCst);
        assert!(latch.is_started());

        latch.reset();
        let replacement = latch.flight();
        assert!(!Arc::ptr_eq(&first, &replacement));
        assert!(!latch.is_started(), "reset must clear the latch");

        latch.reset_if_current(&first);
        assert!(
            Arc::ptr_eq(&replacement, &latch.flight()),
            "a stale flight must not replace the current flight"
        );
    }

    /// A caller that captured a flight before reset cannot initialize that
    /// stale generation after the replacement becomes current.
    #[tokio::test]
    async fn start_latch_stale_flight_cannot_initialize_after_reset() {
        let latch = StartLatch::default();
        let stale = latch.flight();

        latch.reset();

        assert!(latch.claim(&stale).await.is_none());
        let current = latch.flight();
        assert!(latch.claim(&current).await.is_some());
    }

    /// Concurrent callers share one `OnceCell` initializer, preserving the
    /// single-spawn guarantee while every caller receives the stored outcome.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn start_latch_single_winner_under_contention() {
        use std::sync::atomic::AtomicUsize;

        let latch = Arc::new(StartLatch::default());
        let winners = Arc::new(AtomicUsize::new(0));
        let barrier = Arc::new(tokio::sync::Barrier::new(16));

        let handles: Vec<_> = (0..16)
            .map(|_| {
                let latch = Arc::clone(&latch);
                let winners = Arc::clone(&winners);
                let barrier = Arc::clone(&barrier);
                tokio::spawn(async move {
                    barrier.wait().await;
                    let flight = latch.flight();
                    let outcome = flight
                        .outcome
                        .get_or_init(|| async {
                            flight.begun.store(true, Ordering::SeqCst);
                            winners.fetch_add(1, Ordering::SeqCst);
                            Ok(())
                        })
                        .await;
                    assert!(outcome.is_ok());
                })
            })
            .collect();
        for h in handles {
            h.await.expect("task panicked");
        }

        assert_eq!(
            winners.load(Ordering::SeqCst),
            1,
            "exactly one caller may win the start latch"
        );
        assert!(latch.is_started());
    }

    /// I2: a network/broadcast rejection from `register_identity_with_funding`
    /// maps to the dedicated `IdentityCreateRejected` envelope (not the generic
    /// `WalletBackend` fallback). Structural — no string parsing.
    #[test]
    fn map_identity_register_error_classifies_rejection() {
        let inner = platform_wallet::error::PlatformWalletError::TransactionBroadcast(
            "rejected".to_string(),
        );
        let mapped = map_identity_register_error(inner);
        assert!(
            matches!(mapped, TaskError::IdentityCreateRejected { .. }),
            "Expected IdentityCreateRejected, got: {mapped:?}"
        );
    }

    /// The wallet refuses a new lock below its estimate of what the identity's
    /// keys need before anything is built. The user is told the minimum to
    /// enter, as for DET's own pre-check, not the generic retry envelope.
    #[test]
    fn map_identity_register_error_reports_funding_below_the_keys_minimum() {
        let mapped = map_identity_register_error(
            platform_wallet::error::PlatformWalletError::IdentityFundingBelowMinimum {
                funding_duffs: 40_000,
                minimum_duffs: 52_000,
            },
        );
        assert!(
            matches!(
                mapped,
                TaskError::AssetLockAmountBelowNetworkFee {
                    amount_duffs: 40_000,
                    minimum_duffs: 52_000,
                }
            ),
            "Expected AssetLockAmountBelowNetworkFee, got: {mapped:?}"
        );
    }

    #[test]
    fn map_identity_register_error_classifies_already_consumed_asset_lock() {
        let mapped = map_identity_register_error(already_consumed_wallet_error());
        assert!(
            matches!(mapped, TaskError::AssetLockOutPointAlreadyConsumed { .. }),
            "Expected AssetLockOutPointAlreadyConsumed, got: {mapped:?}"
        );
    }

    /// An SDK broadcast rejection with no dedicated classification must still
    /// land in `IdentityCreateRejected` — not the generic `PlatformRejected`
    /// — so registration keeps its retained-funding-lock recovery guidance.
    #[test]
    fn map_identity_register_error_falls_back_for_unmapped_broadcast_rejection() {
        let mapped = map_identity_register_error(unmapped_broadcast_rejection_wallet_error());
        assert!(
            matches!(mapped, TaskError::IdentityCreateRejected { .. }),
            "Expected IdentityCreateRejected, got: {mapped:?}"
        );
    }

    /// I3: an asset-lock finality failure surfaced during identity register
    /// maps to `AssetLockFinalityTimeout`, regardless of which finality
    /// sub-variant fired upstream.
    #[test]
    fn map_identity_register_error_classifies_finality_timeout() {
        let outpoint = dash_sdk::dpp::dashcore::OutPoint::new(
            dash_sdk::dpp::dashcore::Txid::from_byte_array([0u8; 32]),
            0,
        );
        let inner = platform_wallet::error::PlatformWalletError::FinalityTimeout(outpoint);
        let mapped = map_identity_register_error(inner);
        assert!(
            matches!(mapped, TaskError::AssetLockFinalityTimeout { .. }),
            "Expected AssetLockFinalityTimeout, got: {mapped:?}"
        );
    }

    /// I4: precondition / wallet-state failures fall through to the generic
    /// `WalletBackend` envelope — they are neither rejections nor finality
    /// timeouts.
    #[test]
    fn map_identity_register_error_falls_through_for_other() {
        let inner = platform_wallet::error::PlatformWalletError::WalletLocked;
        let mapped = map_identity_register_error(inner);
        assert!(
            matches!(mapped, TaskError::WalletBackend { .. }),
            "Expected WalletBackend fallthrough, got: {mapped:?}"
        );
    }

    /// An incomplete identity-discovery scan means "we do not know", not "this
    /// identity is not in the wallet": it must not classify as `NotManaged`,
    /// whose user-facing advice is to reload the identity.
    #[test]
    fn map_identity_register_error_discovery_incomplete_is_not_not_managed() {
        let inner = platform_wallet::error::PlatformWalletError::IdentityDiscoveryIncomplete {
            start_index: 0,
            probed: 20,
            failed_probes: 3,
            source: Box::new(dash_sdk::Error::Config("no node reachable".to_string())),
        };
        assert!(
            matches!(identity_op_error_kind(&inner), IdentityOpErrorKind::Other),
            "an unanswered discovery probe must not claim the identity is unmanaged"
        );
        assert!(
            matches!(
                map_identity_register_error(inner),
                TaskError::WalletBackend { .. }
            ),
            "the register façade wraps it in the generic envelope"
        );
    }

    #[test]
    fn an_own_top_up_timeout_with_its_funding_saved_says_to_use_it() {
        let identity_id = dash_sdk::platform::Identifier::from([1; 32]);
        let out_point = dash_sdk::dpp::dashcore::OutPoint::new(
            dash_sdk::dpp::dashcore::Txid::from_byte_array([9; 32]),
            0,
        );
        let timeout = || {
            map_identity_top_up_error(
                identity_id,
                platform_wallet::error::PlatformWalletError::FinalityTimeout(out_point),
            )
        };
        let saved = funding_saved_or(identity_id, timeout(), Some(([3; 32], out_point)));
        assert!(
            matches!(&saved, TaskError::IdentityTopUpFundingSaved { wallet, out_point: kept, .. }
                if *wallet == [3; 32] && *kept == out_point),
            "{saved:?}"
        );
        assert!(matches!(
            funding_saved_or(identity_id, timeout(), None),
            TaskError::AssetLockFinalityTimeout { .. }
        ));
    }

    /// With several fundings at the slot that can still pay, a failed own
    /// top-up names as saved only the one its timeout reports, never another,
    /// and none when the failure reports none.
    #[test]
    fn an_own_top_up_failure_names_only_the_funding_it_held() {
        use crate::model::asset_lock::confirmed_funding_for_test;
        use platform_wallet::error::PlatformWalletError as P;

        let identity_id = dash_sdk::platform::Identifier::from([1; 32]);
        let owner = ([3; 32], 0);
        let other = confirmed_funding_for_test(1, 50_500);
        let held = confirmed_funding_for_test(2, 50_500);
        let tracked = [other, held.clone()];
        let failure = |error| {
            own_top_up_failure(
                identity_id,
                error,
                Ok(tracked.to_vec()),
                owner,
                Some(50_500),
            )
        };

        let timeout = failure(P::FinalityTimeout(held.out_point));
        assert!(
            matches!(&timeout, TaskError::IdentityTopUpFundingSaved { out_point, .. }
                if *out_point == held.out_point),
            "{timeout:?}"
        );
        let unattributed = failure(P::TransactionBroadcast("rejected".to_string()));
        assert!(
            !matches!(unattributed, TaskError::IdentityTopUpFundingSaved { .. }),
            "{unattributed:?}"
        );
    }

    /// A failure that names no funding transaction is attributed the one
    /// funding held at the slot only when it is the only one that can still
    /// pay; a timeout naming a funding no longer held names none.
    #[test]
    fn an_own_top_up_failure_without_an_outpoint_names_the_only_funding_held() {
        use crate::model::asset_lock::confirmed_funding_for_test;
        use platform_wallet::error::PlatformWalletError as P;
        use platform_wallet::wallet::asset_lock::tracked::AssetLockStatus;

        let identity_id = dash_sdk::platform::Identifier::from([1; 32]);
        let held = confirmed_funding_for_test(2, 50_500);
        let failure = |tracked: &[_], error| {
            own_top_up_failure(
                identity_id,
                error,
                Ok(tracked.to_vec()),
                ([3; 32], 0),
                Some(50_500),
            )
        };
        let rejected = || P::TransactionBroadcast("rejected".to_string());
        let names = |error: &TaskError| match error {
            TaskError::IdentityTopUpFundingSaved { out_point, .. } => Some(*out_point),
            _ => None,
        };

        let only = failure(std::slice::from_ref(&held), rejected());
        assert_eq!(names(&only), Some(held.out_point), "{only:?}");

        let small = confirmed_funding_for_test(3, 5_237);
        let mut used = confirmed_funding_for_test(4, 50_500);
        used.status = AssetLockStatus::Consumed;
        for tracked in [vec![small], vec![used]] {
            assert_eq!(names(&failure(&tracked, rejected())), None);
        }
        let gone = confirmed_funding_for_test(5, 50_500).out_point;
        assert_eq!(names(&failure(&[held], P::FinalityTimeout(gone))), None);

        // Saved funding that cannot be read is not reported as none.
        let unchecked = own_top_up_failure(
            identity_id,
            rejected(),
            Err(TaskError::WalletStateInconsistent),
            ([3; 32], 0),
            Some(50_500),
        );
        assert!(
            matches!(&unchecked, TaskError::IdentityTopUpFundingUnchecked { wallet, source, top_up_failure: Some(failure), .. }
                if *wallet == [3; 32]
                    && matches!(**source, TaskError::WalletStateInconsistent)
                    && matches!(**failure, TaskError::IdentityTopUpRejected { .. })),
            "{unchecked:?}"
        );
        // An unknown outcome keeps its advice to check the balance first.
        let unknown = own_top_up_failure(
            identity_id,
            broadcast_unconfirmed(),
            Err(TaskError::WalletStateInconsistent),
            ([3; 32], 0),
            Some(50_500),
        );
        assert!(
            matches!(unknown, TaskError::TransactionConfirmationUnknown { .. }),
            "{unknown:?}"
        );
        // A failure that sent nothing keeps its own advice.
        for retryable in [false, true] {
            let not_sent = own_top_up_failure(
                identity_id,
                P::AssetLockAbandonedBeforeSend {
                    out_point: gone,
                    reason: "store refused the row".to_string(),
                    retryable,
                },
                Err(TaskError::WalletStateInconsistent),
                ([3; 32], 0),
                Some(50_500),
            );
            assert!(
                matches!(
                    not_sent,
                    TaskError::AssetLockNotSent { .. }
                        | TaskError::AssetLockNotSentPermanently { .. }
                ),
                "{not_sent:?}"
            );
        }
    }

    /// I5: the top-up façade carries the identity_id into the rejection
    /// variant so the user-facing message references the affected identity.
    #[test]
    fn map_identity_top_up_error_carries_identity_id() {
        let identity_id = dash_sdk::platform::Identifier::random();
        let inner = platform_wallet::error::PlatformWalletError::TransactionBroadcast(
            "rejected".to_string(),
        );
        let mapped = map_identity_top_up_error(identity_id, inner);
        match mapped {
            TaskError::IdentityTopUpRejected {
                identity_id: got, ..
            } => assert_eq!(got, identity_id, "identity_id must be preserved"),
            other => panic!("Expected IdentityTopUpRejected, got: {other:?}"),
        }
    }

    #[test]
    fn map_identity_top_up_error_classifies_already_consumed_asset_lock() {
        let mapped = map_identity_top_up_error(
            dash_sdk::platform::Identifier::random(),
            already_consumed_wallet_error(),
        );
        assert!(
            matches!(mapped, TaskError::AssetLockOutPointAlreadyConsumed { .. }),
            "Expected AssetLockOutPointAlreadyConsumed, got: {mapped:?}"
        );
    }

    /// An unclassified SDK broadcast rejection during top-up must still land
    /// in `IdentityTopUpRejected`, carrying the affected identity, rather
    /// than the generic `PlatformRejected`.
    #[test]
    fn map_identity_top_up_error_falls_back_for_unmapped_broadcast_rejection() {
        let identity_id = dash_sdk::platform::Identifier::random();
        let mapped =
            map_identity_top_up_error(identity_id, unmapped_broadcast_rejection_wallet_error());
        match mapped {
            TaskError::IdentityTopUpRejected {
                identity_id: got, ..
            } => assert_eq!(got, identity_id, "identity_id must be preserved"),
            other => panic!("Expected IdentityTopUpRejected, got: {other:?}"),
        }
    }

    /// A top-up against an identity the wallet has not registered
    /// (`IdentityNotFound` / `IdentityIndexNotSet`) maps to the dedicated
    /// `IdentityNotManaged` envelope — not the "retry in a moment" fallback —
    /// carrying the id, and its message names the id and tells the user to
    /// reload the identity.
    #[test]
    fn map_identity_top_up_error_not_managed_is_actionable() {
        use platform_wallet::error::PlatformWalletError as P;
        for inner in [
            P::IdentityNotFound(dash_sdk::platform::Identifier::random()),
            P::IdentityIndexNotSet(dash_sdk::platform::Identifier::random()),
        ] {
            let identity_id = dash_sdk::platform::Identifier::random();
            let mapped = map_identity_top_up_error(identity_id, inner);
            let TaskError::IdentityNotManaged {
                identity_id: got, ..
            } = &mapped
            else {
                panic!("Expected IdentityNotManaged, got: {mapped:?}");
            };
            assert_eq!(*got, identity_id, "identity_id must be preserved");
            let msg = mapped.to_string();
            assert!(
                msg.contains(&format!("{identity_id}")),
                "message must name the identity id: {msg}"
            );
            let lower = msg.to_lowercase();
            assert!(
                lower.contains("reload"),
                "message must tell the user to reload the identity: {msg}"
            );
            assert!(
                !lower.contains("retry in a moment"),
                "must not be the transient-retry fallback: {msg}"
            );
        }
    }

    /// Registration creates the identity, so a `not-managed` classification on
    /// the register path folds into the generic `WalletBackend` envelope rather
    /// than the top-up-only `IdentityNotManaged` variant.
    #[test]
    fn map_identity_register_error_not_managed_folds_to_generic() {
        let inner = platform_wallet::error::PlatformWalletError::IdentityNotFound(
            dash_sdk::platform::Identifier::random(),
        );
        assert!(
            matches!(
                map_identity_register_error(inner),
                TaskError::WalletBackend { .. }
            ),
            "register path must not produce IdentityNotManaged"
        );
    }

    /// Cold-boot warm-start shaping: a funded wallet seeds its addresses + a
    /// cursor; a successfully-synced-but-empty wallet seeds the cursor alone (so
    /// the label reads "synced", not "never synced"); a wallet that never
    /// completed a sync (`sync_timestamp == 0`, no addresses) is dropped; and an
    /// unresolvable wallet id is dropped.
    #[test]
    fn platform_warm_start_seed_shapes_entries_and_gates_cursor() {
        let funded: WalletId = [1u8; 32];
        let synced_empty: WalletId = [2u8; 32];
        let never_synced: WalletId = [3u8; 32];
        let unresolved: WalletId = [4u8; 32];

        let entry = |hash: [u8; 20], balance: u64, nonce: u32| PlatformAddressEntry {
            hash,
            balance,
            nonce,
            account: 0,
            index: Some(0),
        };
        let per_wallet: Vec<(WalletId, Vec<PlatformAddressEntry>, u64, u64)> = vec![
            (funded, vec![entry([0xAAu8; 20], 500, 7)], 1_700, 900),
            (synced_empty, vec![], 1_700, 900),
            (never_synced, vec![], 0, 0),
            (unresolved, vec![entry([0xBBu8; 20], 1, 1)], 1_700, 900),
        ];

        // Identity resolver, except `unresolved` maps to no DET seed hash.
        let out: std::collections::BTreeMap<_, _> =
            platform_warm_start_seed(per_wallet, |w| (*w != unresolved).then_some(*w))
                .into_iter()
                .map(|(seed_hash, entries, cursor)| (seed_hash, (entries, cursor)))
                .collect();

        assert_eq!(
            out.len(),
            2,
            "never-synced and unresolvable wallets are dropped"
        );

        let funded_out = out.get(&funded).expect("funded wallet seeds");
        assert_eq!(funded_out.0, vec![entry([0xAAu8; 20], 500, 7)]);
        assert_eq!(funded_out.1, Some((1_700, 900)));

        let empty_out = out
            .get(&synced_empty)
            .expect("synced-empty wallet seeds a cursor");
        assert!(empty_out.0.is_empty(), "no addresses to seed");
        assert_eq!(
            empty_out.1,
            Some((1_700, 900)),
            "a completed sync warm-starts the cursor even with no funds"
        );

        assert!(
            !out.contains_key(&never_synced),
            "no timestamp and no addresses leaves the wallet never-synced"
        );
        assert!(
            !out.contains_key(&unresolved),
            "an unresolvable wallet id is dropped"
        );
    }

    /// A network/broadcast rejection from the orchestrated platform-address
    /// funding maps to the dedicated `PlatformAddressFundRejected` envelope
    /// (not the generic `WalletBackend` fallback). Structural — no string
    /// parsing.
    #[test]
    fn map_platform_address_fund_error_classifies_rejection() {
        let inner = platform_wallet::error::PlatformWalletError::TransactionBroadcast(
            "rejected".to_string(),
        );
        let mapped = map_platform_address_fund_error(inner);
        assert!(
            matches!(mapped, TaskError::PlatformAddressFundRejected { .. }),
            "Expected PlatformAddressFundRejected, got: {mapped:?}"
        );
    }

    #[test]
    fn map_platform_address_fund_error_classifies_already_consumed_asset_lock() {
        let mapped = map_platform_address_fund_error(already_consumed_wallet_error());
        assert!(
            matches!(mapped, TaskError::AssetLockOutPointAlreadyConsumed { .. }),
            "Expected AssetLockOutPointAlreadyConsumed, got: {mapped:?}"
        );
    }

    /// An unclassified SDK broadcast rejection during platform-address
    /// funding must still land in `PlatformAddressFundRejected`, preserving
    /// the existing-lock recovery instructions, rather than the generic
    /// `PlatformRejected`.
    #[test]
    fn map_platform_address_fund_error_falls_back_for_unmapped_broadcast_rejection() {
        let mapped = map_platform_address_fund_error(unmapped_broadcast_rejection_wallet_error());
        assert!(
            matches!(mapped, TaskError::PlatformAddressFundRejected { .. }),
            "Expected PlatformAddressFundRejected, got: {mapped:?}"
        );
    }

    /// An asset-lock finality failure surfaced during orchestrated platform
    /// funding reuses the shared `AssetLockFinalityTimeout` envelope.
    #[test]
    fn map_platform_address_fund_error_classifies_finality_timeout() {
        let outpoint = dash_sdk::dpp::dashcore::OutPoint::new(
            dash_sdk::dpp::dashcore::Txid::from_byte_array([0u8; 32]),
            0,
        );
        let inner = platform_wallet::error::PlatformWalletError::FinalityTimeout(outpoint);
        let mapped = map_platform_address_fund_error(inner);
        assert!(
            matches!(mapped, TaskError::AssetLockFinalityTimeout { .. }),
            "Expected AssetLockFinalityTimeout, got: {mapped:?}"
        );
    }

    /// Precondition / wallet-state failures fall through to the generic
    /// `WalletBackend` envelope.
    #[test]
    fn map_platform_address_fund_error_falls_through_for_other() {
        let inner = platform_wallet::error::PlatformWalletError::WalletLocked;
        let mapped = map_platform_address_fund_error(inner);
        assert!(
            matches!(mapped, TaskError::WalletBackend { .. }),
            "Expected WalletBackend fallthrough, got: {mapped:?}"
        );
    }

    /// The orchestrator-vs-manual gate is decided by upstream's own pool
    /// membership: `WalletBackend::platform_address_in_pool` converts a
    /// `PlatformAddress` to the upstream `PlatformP2PKHAddress` and asks
    /// `ManagedPlatformAccount::contains_platform_address`. This pins that exact
    /// semantic offline — building a real upstream `ManagedPlatformAccount` from
    /// a known platform-payment account xpub and asserting an address inside the
    /// pre-generated pool is recognised while a foreign one is not. (The full
    /// helper needs a resolved `PlatformWallet`, which isn't constructible
    /// offline; this covers the membership logic the helper delegates to.)
    #[test]
    fn upstream_pool_membership_distinguishes_in_pool_from_foreign() {
        use dash_sdk::dpp::dashcore::Network;
        use dash_sdk::dpp::key_wallet::bip32::{ChildNumber, DerivationPath};
        use dash_sdk::dpp::key_wallet::managed_account::address_pool::AddressPoolType;
        use dash_sdk::dpp::key_wallet::{
            AddressPool, KeySource, ManagedPlatformAccount, PlatformP2PKHAddress,
        };

        let network = Network::Testnet;
        let seed = crate::test_support::keys::seed();

        // DIP-17 platform-payment account path: m/9'/coin'/17'/0'/0' (coin 1' on
        // testnet). The pool appends the non-hardened leaf, matching DET's
        // `platform_payment_path`.
        let account_path = DerivationPath::from(vec![
            ChildNumber::Hardened(ChildIndex::new_const(9)),
            ChildNumber::Hardened(ChildIndex::new_const(1)),
            ChildNumber::Hardened(ChildIndex::new_const(17)),
            ChildNumber::Hardened(ChildIndex::ZERO),
            ChildNumber::Hardened(ChildIndex::ZERO),
        ]);
        let account_xpub = account_path
            .derive_pub_ecdsa_for_master_seed(&seed, network)
            .expect("derive account xpub");

        let pool = AddressPool::new(
            account_path,
            AddressPoolType::Absent,
            20,
            network,
            &KeySource::Public(account_xpub),
        )
        .expect("build pool");
        let account = ManagedPlatformAccount::new(ChildIndex::ZERO, ChildIndex::ZERO, pool, false);

        // An address the pool actually generated is recognised as in-pool.
        let in_pool = *account
            .all_platform_addresses()
            .first()
            .expect("pre-generated pool is non-empty");
        assert!(
            account.contains_platform_address(&in_pool),
            "a pre-generated pool address must be recognised"
        );

        // A foreign address (not derived from this account) is not in the pool.
        let foreign = PlatformP2PKHAddress::new([0xAB; 20]);
        assert!(
            !account.contains_platform_address(&foreign),
            "a foreign address must not be recognised as in-pool"
        );
    }

    /// The seedless bridge keys off the BIP44 account xpub. The DET
    /// account xpub (`Wallet::new_from_seed`) must equal the upstream
    /// account xpub for the SAME seed, so the watch-only wallet rebuilt
    /// from the persisted manifest resolves back to DET's seed hash.
    /// Locks the cryptographic invariant the
    /// [`WalletBackend::load_from_persistor_seedless`] gate relies on.
    #[test]
    fn bridge_account_xpub_matches_upstream_for_same_seed() {
        use dash_sdk::dpp::key_wallet::wallet::Wallet as UpstreamWallet;
        use dash_sdk::dpp::key_wallet::wallet::initialization::WalletAccountCreationOptions;

        let seed = crate::test_support::keys::seed();
        let network = Network::Testnet;

        // DET side: what DET persists as `xpub_encoded`.
        let det = crate::model::wallet::Wallet::new_from_seed(seed, network, None, None)
            .expect("DET wallet");
        let det_xpub = det.master_bip44_ecdsa_extended_public_key.encode().to_vec();

        // Upstream side: the watch-only manifest carries the same account
        // xpub on the BIP44 account.
        let up =
            UpstreamWallet::from_seed_bytes(seed, network, WalletAccountCreationOptions::Default)
                .expect("upstream wallet");
        let up_xpub = bip44_account0_xpub(up.accounts.all_accounts())
            .map(|x| x.encode().to_vec())
            .expect("upstream BIP44 account");

        assert_eq!(
            det_xpub, up_xpub,
            "DET and upstream must agree on the BIP44 account xpub for the same seed"
        );

        // A bridge built from DET's sidecar resolves the matching xpub to
        // the DET seed hash, and rejects a non-matching xpub.
        let seed_hash = det.seed_hash();
        let bridge: std::collections::HashMap<Vec<u8>, WalletSeedHash> =
            std::iter::once((det_xpub.clone(), seed_hash)).collect();
        assert_eq!(
            bridge.get(&up_xpub).copied(),
            Some(seed_hash),
            "matching account xpub must resolve to the DET seed hash"
        );

        let other = crate::model::wallet::Wallet::new_from_seed(
            crate::test_support::keys::seed(),
            network,
            None,
            None,
        )
        .expect("other wallet");
        let other_xpub = other
            .master_bip44_ecdsa_extended_public_key
            .encode()
            .to_vec();
        assert!(
            !bridge.contains_key(&other_xpub),
            "a non-matching account xpub must be rejected by the gate"
        );
    }

    /// `WalletId` is independent of the account-xpub depth: the same seed yields
    /// the same `WalletId` whether or not BIP44 accounts are created. An upstream
    /// `get_wallet(wallet_id)` hit therefore proves the entry shares this seed's
    /// root, so the fund-routing gate's account-xpub comparison is the only thing
    /// that can vary — the invariant the gate relies on.
    #[test]
    fn wallet_id_is_independent_of_account_creation() {
        use dash_sdk::dpp::key_wallet::wallet::Wallet as UpstreamWallet;
        use dash_sdk::dpp::key_wallet::wallet::initialization::WalletAccountCreationOptions;

        let seed = crate::test_support::keys::seed();
        let network = Network::Testnet;

        let with_accounts =
            UpstreamWallet::from_seed_bytes(seed, network, WalletAccountCreationOptions::Default)
                .expect("wallet with accounts");
        let without_accounts =
            UpstreamWallet::from_seed_bytes(seed, network, WalletAccountCreationOptions::None)
                .expect("wallet without accounts");

        assert_eq!(
            with_accounts.wallet_id, without_accounts.wallet_id,
            "WalletId must not depend on which accounts were created"
        );
    }

    /// Issue #7 regression guard: on a FRESH wallet the fund-routing gate's two
    /// BIP44 account-0 xpubs must agree byte-for-byte. Two independent
    /// `from_seed_bytes(Default)` builds (the gate's expected vs just-created
    /// sides), DET's published `master_bip44_ecdsa_extended_public_key`, and a
    /// bincode persist round-trip (the watch-only reload path) must ALL encode
    /// identically — same depth/parent_fingerprint/child_number, not just
    /// pubkey+chaincode. If this ever diverges, the gate rejects fresh wallets
    /// and every wallet dead-ends in `WalletNotLoaded`. Empirically the layers
    /// agree (issue #7 is not a pure-derivation/persistence defect).
    #[test]
    fn fresh_bip44_account0_xpub_is_stable_across_gate_sides() {
        use dash_sdk::dpp::key_wallet::account::{AccountType, StandardAccountType};
        use dash_sdk::dpp::key_wallet::wallet::Wallet as UpstreamWallet;
        use dash_sdk::dpp::key_wallet::wallet::initialization::WalletAccountCreationOptions;

        let seed = crate::test_support::keys::seed();
        let network = Network::Testnet;

        let find_bip44_0 = |w: &UpstreamWallet| {
            bip44_account0_xpub(w.accounts.all_accounts())
                .expect("a fresh Default wallet must contain a BIP44 account-0")
        };

        let a = find_bip44_0(
            &UpstreamWallet::from_seed_bytes(seed, network, WalletAccountCreationOptions::Default)
                .expect("wallet a"),
        );
        let b = find_bip44_0(
            &UpstreamWallet::from_seed_bytes(seed, network, WalletAccountCreationOptions::Default)
                .expect("wallet b"),
        );
        assert_eq!(
            a.encode(),
            b.encode(),
            "two fresh from_seed_bytes BIP44 account-0 xpubs must encode identically"
        );

        let det = crate::model::wallet::Wallet::new_from_seed(seed, network, None, None)
            .expect("DET wallet");
        assert_eq!(
            det.master_bip44_ecdsa_extended_public_key.encode(),
            a.encode(),
            "DET's published xpub must match the upstream-derived one (the bridge invariant)"
        );

        // Watch-only reload path: the persister stores the xpub as a bincode
        // blob and the loader reads it back. That round-trip must not change the
        // encoding, or a freshly-registered wallet would fail the gate on the
        // next boot.
        use platform_wallet::changeset::AccountRegistrationEntry;
        let entry = AccountRegistrationEntry {
            account_type: AccountType::Standard {
                index: ChildIndex::ZERO,
                standard_account_type: StandardAccountType::BIP44Account,
            },
            account_xpub: a,
        };
        let cfg = bincode::config::standard();
        let bytes = bincode::serde::encode_to_vec(&entry, cfg).expect("encode entry");
        let (decoded, _): (AccountRegistrationEntry, usize) =
            bincode::serde::decode_from_slice(&bytes, cfg).expect("decode entry");
        assert_eq!(
            decoded.account_xpub.encode(),
            a.encode(),
            "bincode round-trip must preserve the account xpub encoding"
        );
    }

    fn shield_preflight(
        usable_balance_credits: u64,
        fee_reserve_credits: u64,
    ) -> platform_wallet::ShieldedShieldPreflight {
        let max_shieldable_credits = usable_balance_credits.saturating_sub(fee_reserve_credits);
        platform_wallet::ShieldedShieldPreflight {
            can_shield: max_shieldable_credits > 0,
            account_balance_credits: usable_balance_credits,
            usable_balance_credits,
            fee_reserve_credits,
            max_shieldable_credits,
            reason: None,
        }
    }

    /// Upstream's capacity refusal reports the usable balance, which still
    /// holds the fee reserve. The user is shown the planner's own maximum.
    #[test]
    fn a_shield_above_capacity_states_the_planner_maximum() {
        use platform_wallet::error::PlatformWalletError as P;
        const USABLE: u64 = 300_000_000_000;
        const RESERVE: u64 = 100_000_000_000;

        let mapped = shield_capacity_exceeded_error(
            P::PlatformShieldCapacityExceeded {
                available: USABLE,
                required: USABLE + RESERVE,
            },
            Ok(shield_preflight(USABLE, RESERVE)),
            USABLE,
        );

        assert!(
            matches!(
                mapped,
                TaskError::ShieldFromPlatformCapacityExceeded {
                    max_shieldable,
                    ..
                } if max_shieldable == USABLE - RESERVE
            ),
            "{mapped:?}"
        );
        let message = mapped.to_string();
        assert!(
            message.contains(&crate::model::fee_estimation::format_credits_as_dash(
                USABLE - RESERVE
            )),
            "{message}"
        );
        assert!(
            !message.contains(&crate::model::fee_estimation::format_credits_as_dash(
                USABLE
            )),
            "{message}"
        );
    }

    /// A selected input can hold less than the cached balance the planner
    /// read, so upstream refuses an amount within the planner's maximum. That
    /// maximum would say the amount fits, so the message states none.
    #[test]
    fn a_live_shortfall_within_the_planner_maximum_states_no_maximum() {
        use platform_wallet::error::PlatformWalletError as P;
        const USABLE: u64 = 300_000_000_000;
        const RESERVE: u64 = 100_000_000_000;
        const MAX: u64 = USABLE - RESERVE;

        for amount in [MAX, MAX - 1] {
            let mapped = shield_capacity_exceeded_error(
                P::PlatformShieldCapacityExceeded {
                    available: 50_000_000_000,
                    required: amount + RESERVE,
                },
                Ok(shield_preflight(USABLE, RESERVE)),
                amount,
            );

            assert!(
                matches!(mapped, TaskError::ShieldFromPlatformBalanceChanged { .. }),
                "{mapped:?}"
            );
            let message = mapped.to_string();
            assert!(
                !message.contains(&crate::model::fee_estimation::format_credits_as_dash(MAX)),
                "{message}"
            );
            assert!(message.contains("try again"), "{message}");
        }
    }

    /// When no address can keep the fee reserve back, upstream reports the
    /// whole account balance, but nothing at all can be shielded — so the
    /// message says so instead of pointing at a Max of zero.
    #[test]
    fn a_shield_with_no_fee_bearing_address_says_nothing_can_be_shielded() {
        use platform_wallet::error::PlatformWalletError as P;
        const BALANCE: u64 = 50_000_000_000;
        const RESERVE: u64 = 100_000_000_000;
        let mut preflight = shield_preflight(0, RESERVE);
        preflight.account_balance_credits = BALANCE;

        let mapped = shield_capacity_exceeded_error(
            P::PlatformShieldCapacityExceeded {
                available: BALANCE,
                required: 1 + RESERVE,
            },
            Ok(preflight),
            1,
        );

        assert!(
            matches!(
                mapped,
                TaskError::ShieldFromPlatformNothingShieldable { .. }
            ),
            "{mapped:?}"
        );
        let message = mapped.to_string();
        assert!(!message.contains("Max"), "{message}");
        assert!(message.contains("nothing can be shielded"), "{message}");
    }

    /// Without a fresh plan there is no trustworthy maximum to state, so the
    /// refusal falls back to the generic wallet envelope rather than a guess.
    #[test]
    fn a_shield_capacity_refusal_without_a_plan_states_no_maximum() {
        use platform_wallet::error::PlatformWalletError as P;

        let mapped = shield_capacity_exceeded_error(
            P::PlatformShieldCapacityExceeded {
                available: 7,
                required: 9,
            },
            Err(P::ShieldedNotBound),
            9,
        );

        assert!(
            matches!(mapped, TaskError::WalletBackend { .. }),
            "{mapped:?}"
        );
    }

    /// `map_shielded_op_error` must route an ambiguous post-broadcast
    /// `ShieldedSpendUnconfirmed` to the per-operation `*ConfirmationUnknown`
    /// variant keyed off `operation`, so the UI surfaces the correct
    /// "do not re-submit" message and never falsely reports success. A wrong
    /// route here is a funds-safety bug (the user re-spends thinking it failed),
    /// so this guards the exact string keys upstream emits.
    #[test]
    fn map_shielded_op_error_routes_spend_unconfirmed_by_operation() {
        use platform_wallet::error::PlatformWalletError as P;
        let unconfirmed = |op: &'static str| P::ShieldedSpendUnconfirmed {
            operation: op,
            reason: "ambiguous broadcast".to_string(),
        };

        assert!(matches!(
            map_shielded_op_error(unconfirmed("shield")),
            TaskError::ShieldCreditsConfirmationUnknown { .. }
        ));
        assert!(matches!(
            map_shielded_op_error(unconfirmed("transfer")),
            TaskError::ShieldedTransferConfirmationUnknown { .. }
        ));
        assert!(matches!(
            map_shielded_op_error(unconfirmed("unshield")),
            TaskError::UnshieldConfirmationUnknown { .. }
        ));
        assert!(matches!(
            map_shielded_op_error(unconfirmed("withdraw")),
            TaskError::ShieldedWithdrawalConfirmationUnknown { .. }
        ));
        // An operation name from a newer upstream must fall through to the
        // generic wrapper rather than silently mis-routing.
        assert!(matches!(
            map_shielded_op_error(unconfirmed("future-op")),
            TaskError::WalletBackend { .. }
        ));
    }

    /// The not-bound / not-configured shielded preconditions map to their
    /// dedicated typed variants (not the generic `WalletBackend` wrapper) so
    /// callers can react and the UI can guide the user to unlock / restart.
    #[test]
    fn map_shielded_op_error_maps_bind_preconditions() {
        use platform_wallet::error::PlatformWalletError as P;
        assert!(matches!(
            map_shielded_op_error(P::ShieldedNotBound),
            TaskError::ShieldedNotBound
        ));
    }

    /// Debit-pending and the two recovery outcomes carry guidance the generic
    /// `WalletBackend` envelope ("please retry") would contradict, so each
    /// routes to its own typed variant with its identifying field intact.
    #[test]
    fn map_shielded_op_error_routes_recovery_and_debit_pending() {
        use platform_wallet::error::PlatformWalletError as P;

        let identity_bytes = [0x5D; 32];
        match map_shielded_op_error(P::ShieldedIdentityDebitPending {
            identity_id: identity_bytes,
        }) {
            TaskError::ShieldedIdentityDebitPending { identity_id, .. } => {
                assert_eq!(
                    identity_id,
                    dash_sdk::platform::Identifier::from(identity_bytes)
                );
            }
            other => panic!("Expected ShieldedIdentityDebitPending, got: {other:?}"),
        }

        for expected in [Some(3), None] {
            match map_shielded_op_error(P::ShieldedRecoveryCorrupted {
                account_index: expected,
                reason: "row 7 is damaged".to_string(),
            }) {
                TaskError::ShieldedRecoveryCorrupted { account_index, .. } => {
                    assert_eq!(account_index, expected);
                }
                other => panic!("Expected ShieldedRecoveryCorrupted, got: {other:?}"),
            }
        }

        match map_shielded_op_error(P::ShieldedRecoveryKeysRequired {
            account_index: 2,
            reason: "viewing keys missing".to_string(),
        }) {
            TaskError::ShieldedRecoveryKeysRequired { account_index, .. } => {
                assert_eq!(account_index, 2);
            }
            other => panic!("Expected ShieldedRecoveryKeysRequired, got: {other:?}"),
        }
    }

    /// A resume to another shielded recipient than the recorded one is refused
    /// the same way every time, so it must not take the generic envelope,
    /// whose message tells the user to retry.
    #[test]
    fn map_shielded_op_error_routes_recipient_mismatch_away_from_retry_advice() {
        use platform_wallet::error::PlatformWalletError as P;

        let mapped = map_shielded_op_error(P::AssetLockRecipientMismatch {
            out_point: dash_sdk::dpp::dashcore::OutPoint::null(),
            recorded: [0x11; 43],
            requested: [0x22; 43],
        });
        assert!(
            matches!(mapped, TaskError::ShieldedFundingRecipientMismatch { .. }),
            "Expected ShieldedFundingRecipientMismatch, got: {mapped:?}"
        );
        let generic = TaskError::WalletBackend {
            source: Arc::new(P::ShieldedNotBound),
        };
        assert_ne!(
            mapped.to_string(),
            generic.to_string(),
            "a refused resume must not reuse the retry advice"
        );
    }

    /// No identity register / top-up / address-funding flow runs a shielded
    /// op, so these outcomes land in the generic `Other` bucket there.
    #[test]
    fn identity_op_error_kind_buckets_new_shielded_recovery_variants_as_other() {
        use platform_wallet::error::PlatformWalletError as P;
        let errors = [
            P::ShieldedIdentityDebitPending {
                identity_id: [0x5D; 32],
            },
            P::ShieldedRecoveryCorrupted {
                account_index: None,
                reason: "damaged".to_string(),
            },
            P::ShieldedRecoveryKeysRequired {
                account_index: 0,
                reason: "keys missing".to_string(),
            },
        ];
        for error in &errors {
            assert!(
                matches!(identity_op_error_kind(error), IdentityOpErrorKind::Other),
                "Expected IdentityOpErrorKind::Other for {error:?}"
            );
        }
    }

    /// Every network rejection shares the `Rejected` bucket, including a failed
    /// token operation: it carries the SDK rejection that caused it, so the
    /// caller may resubmit exactly as for a plain SDK or broadcast failure.
    #[test]
    fn identity_op_error_kind_buckets_network_rejections_as_rejected() {
        use platform_wallet::error::PlatformWalletError as P;
        let errors = [
            P::TokenOperationFailed {
                operation: "claim",
                source: dash_sdk::Error::Generic("rejected by consensus".to_string()),
            },
            P::Sdk(dash_sdk::Error::Generic(
                "rejected by consensus".to_string(),
            )),
            P::TransactionBroadcast("peer rejected the transaction".to_string()),
        ];
        for error in &errors {
            assert!(
                matches!(identity_op_error_kind(error), IdentityOpErrorKind::Rejected),
                "Expected IdentityOpErrorKind::Rejected for {error:?}"
            );
        }
    }

    fn broadcast_unconfirmed() -> platform_wallet::error::PlatformWalletError {
        platform_wallet::error::PlatformWalletError::TransactionBroadcastUnconfirmed(
            "peer timed out after send".to_string(),
        )
    }

    /// An ambiguous core broadcast must never reach the generic `WalletBackend`
    /// envelope, whose message tells the user to retry: upstream's contract is
    /// that the transaction may already be on the network and must not be
    /// re-submitted. Covers every façade that funds an operation from a core
    /// transaction, so no path can regress to "please retry" independently.
    #[test]
    fn broadcast_unconfirmed_never_maps_to_retry_advice() {
        let identity_id = dash_sdk::platform::Identifier::random();
        let mapped = [
            map_identity_register_error(broadcast_unconfirmed()),
            map_identity_top_up_error(identity_id, broadcast_unconfirmed()),
            map_platform_address_fund_error(broadcast_unconfirmed()),
            map_shielded_op_error(broadcast_unconfirmed()),
            // The payment and asset-lock-creation façades share this one.
            super::payments::map_core_broadcast_error(None, broadcast_unconfirmed()),
            // Resuming a tracked lock: its transaction may already be out.
            super::payments::map_asset_lock_error(broadcast_unconfirmed()),
        ];
        for error in mapped {
            assert!(
                matches!(error, TaskError::TransactionConfirmationUnknown { .. }),
                "Expected TransactionConfirmationUnknown, got: {error:?}"
            );
        }
    }

    #[test]
    fn funding_operations_preserve_the_wallets_dispatch_outcome() {
        use platform_wallet::error::PlatformWalletError as P;
        let mappers: [fn(P) -> TaskError; 6] = [
            map_shielded_op_error,
            map_identity_register_error,
            |e| map_identity_top_up_error(dash_sdk::platform::Identifier::random(), e),
            map_platform_address_fund_error,
            |e| payments::map_core_broadcast_error(None, e),
            payments::map_asset_lock_error,
        ];
        for map in mappers {
            let refused = P::RefusedBeforeDispatch {
                source: Box::new(broadcast_unconfirmed()),
            };
            assert!(matches!(
                map(refused),
                TaskError::WalletPaymentRefusedBeforeDispatch { .. }
            ));

            let held = dash_sdk::dpp::dashcore::OutPoint::null();
            let dispatched = |held_lock| P::PaymentAlreadyDispatched {
                held_lock,
                source: Box::new(P::WalletLocked),
            };
            assert!(matches!(
                map(dispatched(None)),
                TaskError::TransactionConfirmationUnknown { .. }
            ));
            assert!(
                matches!(map(dispatched(Some(held))), TaskError::WalletPaymentFundingLockHeld { source } if source.held_asset_lock() == Some(held))
            );
        }
    }

    /// The two shapes the SDK reports a broadcast in whose result could not be
    /// read: directly, and wrapped once every server has been tried.
    fn unconfirmed_platform_results() -> [platform_wallet::error::PlatformWalletError; 2] {
        use dash_sdk::dapi_client::DapiClientError;
        use dash_sdk::dapi_client::transport::TransportError;
        let unreachable = || {
            dash_sdk::Error::DapiClientError(DapiClientError::Transport(TransportError::Grpc(
                dash_sdk::dapi_grpc::tonic::Status::unavailable("connection refused"),
            )))
        };
        [
            dash_sdk::Error::StateTransitionResultUnconfirmed(Box::new(unreachable())),
            dash_sdk::Error::NoAvailableAddressesToRetry(Box::new(
                dash_sdk::Error::StateTransitionResultUnconfirmed(Box::new(unreachable())),
            )),
        ]
        .map(platform_wallet::error::PlatformWalletError::Sdk)
    }

    /// A request that went out and whose result could not be read may have
    /// completed. Whichever wallet operation it comes back through, the user is
    /// told to check before trying again: shielding from Core, registering,
    /// topping up and funding an address each build a new funding lock on a
    /// retry, so "please retry" can move the amount and pay the fee twice.
    #[test]
    fn an_unconfirmed_platform_result_never_maps_to_retry_advice() {
        type Mapper = fn(platform_wallet::error::PlatformWalletError) -> TaskError;
        let mappers: [(&str, Mapper); 4] = [
            ("shield", map_shielded_op_error),
            ("register", map_identity_register_error),
            ("top up", |e| {
                map_identity_top_up_error(dash_sdk::platform::Identifier::random(), e)
            }),
            ("fund address", map_platform_address_fund_error),
        ];
        for (operation, mapper) in mappers {
            for wallet_error in unconfirmed_platform_results() {
                let error = mapper(wallet_error);
                let TaskError::PlatformResultUnconfirmed { source_error } = &error else {
                    panic!("{operation}: expected PlatformResultUnconfirmed, got {error:?}");
                };
                assert!(source_error.is_state_transition_result_unconfirmed());
                assert_eq!(
                    error.to_string(),
                    "Your request was submitted, but its result could not be confirmed. Check whether it completed before trying again.",
                    "{operation}"
                );
            }
        }
    }

    /// An SDK error the classifier has no dedicated answer for keeps the
    /// generic wallet envelope and its SDK cause, as before; only outcomes the
    /// classifier knows leave it.
    #[test]
    fn map_shielded_op_error_keeps_the_envelope_for_an_unclassified_sdk_error() {
        use platform_wallet::error::PlatformWalletError as P;
        for wallet_error in [
            P::Sdk(dash_sdk::Error::Generic("boom".to_string())),
            unmapped_broadcast_rejection_wallet_error(),
        ] {
            let mapped = map_shielded_op_error(wallet_error);
            let TaskError::WalletBackend { source } = &mapped else {
                panic!("expected WalletBackend, got {mapped:?}");
            };
            assert!(matches!(source.as_ref(), P::Sdk(_)), "{source:?}");
        }
    }

    /// The bucket is distinct from `Other`: an ambiguous broadcast is not a
    /// precondition fault, and collapsing the two would restore the retry
    /// advice for every consumer of `identity_op_error_kind`.
    #[test]
    fn identity_op_error_kind_buckets_broadcast_unconfirmed_separately() {
        let kind = identity_op_error_kind(&broadcast_unconfirmed());
        assert!(
            matches!(kind, IdentityOpErrorKind::ConfirmationUnknown),
            "an ambiguous broadcast must not share a bucket with preconditions"
        );
    }
}

/// Key list entries by masternode identity id. The summary holds the
/// proTxHash in wire order; Platform's identity id is the display order
/// (drive-abci parses the RPC hex into the forward-displayed `ProTxHash`).
fn membership_from_summaries(
    summaries: impl IntoIterator<Item = platform_wallet::masternode::MasternodeListSummary>,
) -> std::collections::BTreeMap<dash_sdk::platform::Identifier, bool> {
    summaries
        .into_iter()
        .map(|summary| {
            (
                dash_sdk::platform::Identifier::from(summary.pro_tx_hash_display()),
                summary.is_evonode,
            )
        })
        .collect()
}

#[cfg(test)]
mod masternode_membership_tests {
    use super::*;
    use dash_sdk::dpp::dashcore::ProTxHash;
    use std::str::FromStr;

    const DISPLAY_HEX: &str = "00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff";

    /// The list key is the id DET loads a masternode under (the explorer /
    /// `protx list` hex), which is also how Platform derives the identity id.
    #[test]
    fn membership_keys_match_the_loaded_masternode_identity_id() {
        let loaded = crate::model::masternode_input::decode_identity_id(DISPLAY_HEX).unwrap();
        let platform = ProTxHash::from_str(DISPLAY_HEX).unwrap().to_byte_array();
        assert_eq!(platform, loaded.to_buffer(), "Platform id = RPC hex bytes");

        let mut wire = loaded.to_buffer();
        wire.reverse();
        let summary = platform_wallet::masternode::MasternodeListSummary {
            pro_tx_hash: wire,
            service_address: None,
            service_addresses: Vec::new(),
            platform_http_port: None,
            operator_public_key: [0; 48],
            voting_key_id: [0; 20],
            platform_node_id: None,
            is_valid: true,
            is_evonode: true,
            has_extended_net_info: false,
            operator_key_is_legacy: false,
        };
        let membership = membership_from_summaries([summary]);
        assert_eq!(membership.get(&loaded), Some(&true));
    }
}

#[cfg(test)]
mod spv_devnet_identity_tests {
    use super::*;

    /// Only Devnet gets a name; Core's `devnet-` datadir prefix and blank
    /// values are normalised away.
    #[test]
    fn the_devnet_name_is_taken_only_on_devnet_without_its_prefix() {
        let named = |network, configured| spv_devnet_name_from(network, configured);
        assert_eq!(
            named(Network::Devnet, Some("humid")).as_deref(),
            Some("humid")
        );
        assert_eq!(
            named(Network::Devnet, Some(" devnet-humid ")).as_deref(),
            Some("humid")
        );
        assert_eq!(named(Network::Devnet, Some("devnet-")), None);
        assert_eq!(named(Network::Devnet, Some("  ")), None);
        assert_eq!(named(Network::Devnet, None), None);
        for network in [Network::Mainnet, Network::Testnet, Network::Regtest] {
            assert_eq!(named(network, Some("humid")), None, "{network:?}");
        }
    }

    /// A devnet client carries the `DevnetConfig` dash-spv requires and the
    /// user agent whose `devnet.devnet-<name>` suffix devnet peers require.
    #[test]
    fn a_devnet_client_identifies_itself_with_its_devnet_name() {
        let config = with_devnet_identity(ClientConfig::new(Network::Devnet), Some("humid"));
        assert_eq!(
            config.devnet.as_ref().map(|d| d.name.as_str()),
            Some("humid")
        );
        assert!(
            config.user_agent.ends_with("(devnet.devnet-humid)/"),
            "user agent: {}",
            config.user_agent
        );
    }

    /// The name configured for the app reaches the SPV client the wallet
    /// backend builds, with Core's `devnet-` prefix dropped. Nothing connects.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_wallet_backend_gives_dash_spv_the_configured_devnet_name() {
        let dir = tempfile::tempdir().expect("tempdir");
        let ctx =
            crate::context::test_support::test_app_context_for_network(dir.path(), Network::Devnet);
        ctx.config.write().expect("config").devnet_name = Some("devnet-humid".to_string());
        let (tx, _events) = tokio::sync::mpsc::channel(32);
        ctx.ensure_wallet_backend(crate::utils::egui_mpsc::SenderAsync::new(
            tx,
            ctx.egui_ctx().clone(),
        ))
        .await
        .expect("wire the wallet backend offline");

        let config = ctx
            .wallet_backend()
            .expect("wallet backend")
            .build_client_config();

        assert_eq!(
            config.devnet.as_ref().map(|d| d.name.as_str()),
            Some("humid")
        );
        assert!(
            config.user_agent.ends_with("(devnet.devnet-humid)/"),
            "user agent: {}",
            config.user_agent
        );
    }

    /// Without a devnet name the client config is left as it was.
    #[test]
    fn a_client_without_a_devnet_name_is_unchanged() {
        let plain = ClientConfig::new(Network::Testnet);
        let user_agent = plain.user_agent.clone();
        let config = with_devnet_identity(plain, None);
        assert!(config.devnet.is_none());
        assert_eq!(config.user_agent, user_agent);
    }
}

#[cfg(test)]
mod permanent_shielded_error_tests {
    use super::*;

    #[test]
    fn permanent_shielded_balance_error_names_amounts() {
        let error = map_shielded_op_error(
            platform_wallet::error::PlatformWalletError::ShieldedInsufficientBalance {
                available: 12,
                required: 34,
            },
        );
        assert!(matches!(
            error,
            TaskError::ShieldedInsufficientBalance { .. }
        ));
        assert!(error.to_string().contains("12"));
        assert!(error.to_string().contains("34"));
        #[cfg(feature = "mcp")]
        {
            let message = error.to_string();
            let wire: rmcp::ErrorData = crate::mcp::error::McpToolError::TaskFailed(error).into();
            assert!(wire.message.contains(&message));
            assert_eq!(wire.code.0, -32004);
        }
    }

    #[test]
    fn permanent_shielded_empty_notes_names_remedy() {
        let error = map_shielded_op_error(
            platform_wallet::error::PlatformWalletError::ShieldedNoUnspentNotes,
        );
        assert!(error.to_string().contains("shield some credits"));
    }
}

#[derive(Debug, PartialEq)]
pub(crate) enum NodeImportMembership {
    Confirmed(bool),
    NotListed,
    Unknown,
}

fn node_import_tip(progress: Option<&dash_sdk::dash_spv::SyncProgress>) -> Option<u32> {
    use dash_sdk::dash_spv::SyncState;
    let progress = progress?;
    let headers = progress.headers().ok()?;
    let nodes = progress.masternodes().ok()?;
    (headers.state() == SyncState::Synced
        && nodes.state() == SyncState::Synced
        && nodes.current_height() >= nodes.block_header_tip_height()
        && nodes.current_height() >= headers.tip_height())
    .then_some(headers.tip_height().max(nodes.block_header_tip_height()))
}

#[cfg(test)]
mod node_import_freshness_tests {
    use super::*;
    use dash_sdk::dash_spv::{BlockHeadersProgress, MasternodesProgress, SyncProgress, SyncState};

    #[test]
    fn node_import_requires_zero_list_lag() {
        for lag in 0..=3 {
            let mut headers = BlockHeadersProgress::default();
            headers.set_state(SyncState::Synced);
            headers.update_tip_height(100 + lag);
            let mut nodes = MasternodesProgress::default();
            nodes.set_state(SyncState::Synced);
            nodes.update_block_header_tip_height(100 + lag);
            nodes.update_current_height(100);
            let mut progress = SyncProgress::default();
            progress.update_headers(headers);
            progress.update_masternodes(nodes);
            assert_eq!(
                node_import_tip(Some(&progress)),
                (lag == 0).then_some(100),
                "lag {lag}"
            );
        }
        assert_eq!(node_import_tip(None), None);
    }
}

fn stable_node_import_membership(
    before: (u64, bool, Option<u32>),
    after: (u64, bool, Option<u32>),
    membership: Option<Option<bool>>,
) -> NodeImportMembership {
    if before != after || !before.1 || before.2.is_none() {
        return NodeImportMembership::Unknown;
    }
    match membership {
        Some(Some(evonode)) => NodeImportMembership::Confirmed(evonode),
        Some(None) => NodeImportMembership::NotListed,
        None => NodeImportMembership::Unknown,
    }
}

#[cfg(test)]
mod node_import_session_tests {
    use super::*;
    #[test]
    fn node_import_session_or_tip_change_is_unknown() {
        for after in [
            (2, true, Some(100)),
            (1, true, Some(101)),
            (1, false, Some(100)),
            (1, true, None),
        ] {
            assert_eq!(
                stable_node_import_membership((1, true, Some(100)), after, Some(Some(true))),
                NodeImportMembership::Unknown
            );
        }
        assert_eq!(
            stable_node_import_membership(
                (1, true, Some(100)),
                (1, true, Some(100)),
                Some(Some(true))
            ),
            NodeImportMembership::Confirmed(true)
        );
    }
}
