pub mod connection_status;
mod contact_info_writes;
mod contested_names_db;
mod contract_token_db;
mod dapi_addresses;
mod dpns_vote_attention;
mod dpns_vote_operations;
mod dpns_vote_preferences;
mod dpns_vote_state;
mod legacy_scheduled_votes;
mod network_context_error;
pub(crate) mod token_registration;
pub(crate) use dpns_vote_operations::DpnsVoterLifecycles;
pub(crate) use dpns_vote_state::DpnsVoteRefreshResults;
pub use network_context_error::NetworkContextError;
pub mod feature_gate;
mod identity_db;
mod identity_names;
#[cfg(test)]
pub(crate) mod lock_probe;
#[cfg(test)]
pub(crate) use identity_db::test_staging;
pub(crate) mod identity_load_registry;
pub mod migration_status;
mod settings_db;
mod system_contracts;
#[cfg(test)]
pub(crate) mod test_support;
mod wallet_balances;
mod wallet_lifecycle;
pub use wallet_lifecycle::BackupPruneReport;
pub use wallet_lifecycle::PrepareGateGuard;

pub use wallet_lifecycle::WalletUnlockRetention;

use crate::app_dir::core_cookie_path;
use crate::backend_task::TaskResult;
use crate::backend_task::error::TaskError;
use crate::config::{Config, NetworkConfig};
use crate::context::feature_gate::ExperimentalFeature;
use crate::context_provider::SpvProvider;
use crate::database::Database;
use crate::model::dpns_voting::{DpnsVoteOperationId, DpnsVoteTargetKey};
use crate::model::fee_estimation::PlatformFeeEstimator;
use crate::model::qualified_identity::{IdentityType, QualifiedIdentity};
use crate::model::request_type::RequestType;
use crate::model::wallet::single_key::SingleKeyHash;
use crate::model::wallet::{PlatformAddressEntry, WalletSeedHash};
use crate::sdk_wrapper::initialize_sdk;
use crate::utils::egui_mpsc::SenderAsync;
use crate::utils::tasks::TaskManager;
use crate::wallet_backend::wallet_context::WalletContext;
use crate::wallet_backend::{
    DetKv, DetWalletBalance, NullSecretPrompt, SecretPrompt, WalletBackend,
};
use arc_swap::{ArcSwap, ArcSwapOption};
use connection_status::ConnectionStatus;
use dash_sdk::dapi_client::AddressList;
use dash_sdk::dashcore_rpc::{Auth, Client};
use dash_sdk::dpp::block::epoch::EpochIndex;
use dash_sdk::dpp::dashcore::Network;
#[cfg(any(test, feature = "testing"))]
use dash_sdk::dpp::data_contract::accessors::v0::DataContractV0Getters;
use dash_sdk::dpp::identity::accessors::IdentityGettersV0;
use dash_sdk::dpp::state_transition::StateTransitionSigningOptions;
use dash_sdk::dpp::state_transition::batch_transition::methods::StateTransitionCreationOptions;
use dash_sdk::dpp::version::PlatformVersion;
use dash_sdk::platform::DataContract;
use dash_sdk::platform::Identifier;
use dash_sdk::{ProtocolVersionInfo, Sdk};
use egui::Context;
use migration_status::MigrationStatus;
use platform_wallet_storage::secrets::SecretStore;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::str::FromStr as _;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError, RwLock, RwLockWriteGuard};
use system_contracts::{SystemContracts, SystemContractsCache};

use crate::model::settings::AppSettings;
use crate::model::user_role::{UserRole, UserRoleCell};

const ANIMATION_REFRESH_TIME: std::time::Duration = std::time::Duration::from_millis(100);
/// Stack budget for SDK proof verification on worker and blocking threads.
pub const SDK_THREAD_STACK_SIZE: usize = 32 * 1024 * 1024;

type DpnsVoteDiagnosticKey = (DpnsVoteOperationId, DpnsVoteTargetKey);
type DpnsVoteDiagnosticEntry = (u64, Arc<TaskError>);
type DpnsVoteDiagnostics = BTreeMap<DpnsVoteDiagnosticKey, DpnsVoteDiagnosticEntry>;

/// A guard that ensures settings cache invalidation happens atomically
///
/// This guard holds a write lock on the cached settings, preventing reads
/// until the k/v update is complete and the cache is properly invalidated.
pub(crate) type SettingsCacheGuard<'a> = RwLockWriteGuard<'a, Option<AppSettings>>;

pub(crate) struct ContactRequestActionClaim<'a> {
    registry: &'a Mutex<HashSet<Identifier>>,
    request_id: Identifier,
}

impl Drop for ContactRequestActionClaim<'_> {
    fn drop(&mut self) {
        self.registry
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&self.request_id);
    }
}

/// Voters DET talks to Platform about at once — the dispatch semaphore, the
/// per-operation submission fan-out, the due-schedule sweep and the proved
/// vote-state refresh all share this single budget.
pub(crate) const MAX_CONCURRENT_DPNS_VOTERS: usize = 4;

/// Startup recovery runs once. Later failures retry only the affected targets.
#[derive(Debug, Default)]
pub(crate) struct DpnsVoteRecovery {
    pub(crate) initialized: bool,
    pub(crate) pending: std::collections::BTreeMap<
        crate::model::dpns_voting::DpnsVoteOperationId,
        std::collections::BTreeSet<crate::model::dpns_voting::DpnsVoteTargetKey>,
    >,
}

#[derive(Debug)]
pub(crate) struct DpnsVoteDispatchCoordinator {
    voter_gates: Mutex<HashMap<Identifier, Arc<tokio::sync::Mutex<()>>>>,
    permits: Arc<tokio::sync::Semaphore>,
}

impl Default for DpnsVoteDispatchCoordinator {
    fn default() -> Self {
        Self {
            voter_gates: Mutex::new(HashMap::new()),
            permits: Arc::new(tokio::sync::Semaphore::new(MAX_CONCURRENT_DPNS_VOTERS)),
        }
    }
}

pub(crate) struct DpnsVoteDispatchGuard {
    _voter: tokio::sync::OwnedMutexGuard<()>,
    _permit: tokio::sync::OwnedSemaphorePermit,
}

impl DpnsVoteDispatchCoordinator {
    pub(crate) async fn acquire(
        &self,
        voter_id: Identifier,
    ) -> Result<DpnsVoteDispatchGuard, TaskError> {
        let voter_gate = self
            .voter_gates
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .entry(voter_id)
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone();
        // Take the per-voter gate first so queued work for one busy voter
        // cannot consume all of the cross-voter capacity.
        let voter = voter_gate.lock_owned().await;
        let permit = Arc::clone(&self.permits)
            .acquire_owned()
            .await
            .map_err(|_| TaskError::DpnsVoteCoordinatorUnavailable)?;
        Ok(DpnsVoteDispatchGuard {
            _voter: voter,
            _permit: permit,
        })
    }
}

#[derive(Debug)]
pub struct AppContext {
    pub(crate) data_dir: PathBuf,
    pub(crate) network: Network,
    /// App-global user role (the persona / disclosure axis). A single
    /// [`UserRoleCell`] is created once by `AppState` and cloned into every
    /// per-network `AppContext`, so setting it on any context is observed by all
    /// of them (present, and lazily created on a later network switch). Never a
    /// per-context cell — that would let the left-nav feature gate read a stale
    /// value on whichever context the app renders from.
    user_role: UserRoleCell,
    pub(crate) db: Arc<Database>,
    pub(crate) sdk: ArcSwap<Sdk>,
    /// TEST SEAM (compiled only into `cargo test` builds): the protocol
    /// version tests declare proven for the current SDK. See
    /// [`test_support::ProvenProtocolVersionOverride`].
    #[cfg(test)]
    pub(crate) proven_protocol_version_for_tests: test_support::ProvenProtocolVersionOverride,
    // SDK context provider (quorum keys via DAPI). Chain sync is SPV-only,
    // owned by upstream platform-wallet.
    spv_context_provider: RwLock<SpvProvider>,
    pub(crate) config: Arc<RwLock<NetworkConfig>>,
    /// The system contracts at the SDK's protocol version; read through
    /// [`Self::dpns_contract`] and its siblings.
    system_contracts: SystemContractsCache,
    pub(crate) core_client: RwLock<Client>,
    pub(crate) has_wallet: AtomicBool,
    /// One-shot-per-session latch for the automatic all-wallets identity sweep.
    /// Set the first time Platform becomes reachable (masternode list `Synced`)
    /// so the sweep runs once; cleared in
    /// [`stop_spv`](Self::stop_spv) so a reconnect re-arms it.
    identity_autodiscovery_fired: AtomicBool,
    /// Per wallet, the shown "identities cannot be searched yet" notice of an
    /// unlock; removed once that wallet is searched, removed, or left behind by
    /// a network switch.
    wallet_search_notices:
        Mutex<HashMap<WalletSeedHash, crate::ui::components::message_banner::BannerHandle>>,
    /// How far this session's most recent load of each identity got, stamped with
    /// the token of the load it belongs to. The single source of truth for whether
    /// a dispatched load is still outstanding and whether it actually succeeded —
    /// a screen that navigated away cannot learn either from its callbacks. Also
    /// gives a load exclusive use of its identity for its whole
    /// check → fetch → insert → seal span. See [`identity_load_registry`].
    identity_loads: identity_load_registry::SharedLoadRegistry,
    wallet_context: Arc<WalletContext>,
    /// Per-identity guards covering every whole-record mutation of one stored
    /// identity. See [`AppContext::identity_record_lock`].
    identity_record_locks: Mutex<HashMap<Identifier, Arc<Mutex<()>>>>,
    identity_profile_names: Mutex<HashMap<Identifier, identity_names::ProfileName>>,
    /// Hard override that keeps this context's UI still whatever the role — set by
    /// automated tests through [`AppState::with_animations`](crate::app::AppState::with_animations).
    ///
    /// Role-driven suppression is *not* stored here: it is derived on every read by
    /// [`animations_enabled`](Self::animations_enabled). The role cell is shared by
    /// every per-network context but a role change only passes through the active
    /// one, so a mirrored copy would go stale on the others.
    animations_disabled: AtomicBool,
    /// Cached settings to avoid repeated k/v reads + bincode decoding.
    /// Use RwLock to allow multiple readers but exclusive writers for cache invalidation.
    cached_settings: RwLock<Option<AppSettings>>,
    /// Frame-safe identity username state (requests, main name, seen outcomes).
    pending_dpns_usernames: RwLock<contested_names_db::UsernameCache>,
    /// Contestant labels read by the progress drawer without storage access.
    dpns_candidate_labels: RwLock<BTreeMap<String, BTreeMap<Identifier, String>>>,
    /// What needs the masternode operator's vote, recomputed on refresh and on
    /// coordinator updates (never per frame). Read by the top-bar chip and nav badge.
    dpns_vote_attention: RwLock<Arc<crate::model::dpns_voting::operator::AttentionSummary>>,
    /// Current masternode-list membership (ProTxHash → is evonode); `None`
    /// until the SPV masternode list is available.
    masternode_list_membership: RwLock<Option<Arc<BTreeMap<Identifier, bool>>>>,
    /// Journal operations published after executor transitions (progress drawer).
    /// Each is shared, so publishing one change copies no other operation.
    dpns_vote_progress: RwLock<Arc<[Arc<crate::model::dpns_voting::DpnsVoteOperation>]>>,
    /// A `Review again` request from the progress drawer for the voting panel.
    dpns_vote_review_request: std::sync::Mutex<Option<crate::model::dpns_voting::DpnsVoteOutcome>>,
    /// Vote operations dismissed in the progress drawer this session.
    dpns_dismissed_vote_operations: std::sync::Mutex<
        std::collections::BTreeSet<crate::model::dpns_voting::DpnsVoteOperationId>,
    >,
    /// A request from outside the voting panel to show one contest by label.
    dpns_votes_name_request: std::sync::Mutex<Option<String>>,
    /// Unix ms of the last completed contest + vote-state refresh; 0 = never.
    dpns_contests_refreshed_at_ms: std::sync::atomic::AtomicU64,
    dpns_refresh_dispatched_at_ms: std::sync::atomic::AtomicU64,
    /// Shared app-level k/v store at `<data_dir>/det-app.sqlite`.
    /// Cross-network, global-scoped slot used for `AppSettings` and other
    /// DET-owned application data that must outlive a single network's
    /// wallet persister. Cheap to clone (`Arc<DetKv>` is `Arc`-backed).
    app_kv: Arc<DetKv>,
    #[cfg(test)]
    det_kv_override: Mutex<Option<DetKv>>,
    /// Shared encrypted HD-seed vault at `<data_dir>/secrets/det-secrets.pwsvault`.
    /// Opened once and handed to every per-network `AppContext` and to the
    /// `WalletBackend`, because the file backend takes an exclusive advisory
    /// lock — a second open of the same vault returns `AlreadyLocked`. Holding
    /// the handle here lets `register_wallet` persist the seed-envelope sidecar
    /// before the wallet backend is wired. Cross-network: a single
    /// imported WIF / HD seed is keyed by its hash, not by the chain prefix.
    secret_store: Arc<SecretStore>,
    // subtasks started by the app context, used for graceful shutdown
    pub(crate) subtasks: Arc<TaskManager>,
    pub(crate) active_token_balance_refresh:
        ArcSwapOption<crate::backend_task::tokens::TokenBalanceRefreshScope>,
    pub(crate) token_creation_acceptance: crate::backend_task::tokens::TokenCreationAcceptance,
    /// Tracks the connection status to currently active network
    pub(crate) connection_status: Arc<ConnectionStatus>,
    /// Tracks the legacy-data migration progress. Cheap to read each
    /// frame from the UI. Always present and idle on fresh installs;
    /// driven by [`MigrationTask::FinishUnwire`](crate::backend_task::migration::MigrationTask).
    pub(crate) migration_status: Arc<MigrationStatus>,
    /// Serializes the whole storage-preparation sequence — backend wiring,
    /// hydration, the legacy drain, and the detached DAPI refresh that keeps
    /// running after the drain publishes terminal status. Held by
    /// [`AppContext::prepare_storage`]; also prevents duplicate password waiters
    /// for the same wallet.
    prepare_gate: tokio::sync::Mutex<()>,
    /// Set after this context completes wiring, migration, and cleanup once.
    /// Read while holding `prepare_gate`, except for the final release store,
    /// so concurrent callers cannot observe partial preparation.
    storage_prepared: AtomicBool,
    /// Test seam: a network switch dispatched from this context waits here
    /// first. See [`AppContext::test_hold_network_switch`].
    #[cfg(feature = "testing")]
    pub(crate) test_network_switch_gate: tokio::sync::Mutex<()>,
    /// Test seam: pause and observe the wallet backend build of this context.
    #[cfg(test)]
    pub(crate) test_wallet_backend_hooks: crate::wallet_backend::BuildTestHooks,
    /// Test seam: a paid task's background balance read waits here before
    /// it starts, so a test can hold it and observe the task finishing first.
    #[cfg(test)]
    pub(crate) test_fee_payer_refresh_gate: tokio::sync::Mutex<()>,
    /// Process-local claim shared by every UI surface before a paid DashPay
    /// request action enters its backend flow.
    contact_request_actions_in_flight: Mutex<HashSet<Identifier>>,
    /// Shared across all contact-info writers on this network.
    pub(crate) contact_info_writes: contact_info_writes::ContactInfoWrites,
    /// Serializes operation journal writes and target-lock acquisition.
    dpns_vote_operation_guard: Mutex<()>,
    /// Bumped under `dpns_vote_operation_guard` when a removed voter is loaded
    /// again; see [`AppContext::dpns_voter_lifecycles`].
    dpns_voter_lifecycles: Mutex<DpnsVoterLifecycles>,
    /// Coordinates proof publication and short state-to-journal validation.
    dpns_vote_state_publications: dpns_vote_state::DpnsVoteStatePublications,
    /// Serializes all nonce-consuming vote submissions per voter across tasks,
    /// while bounding unrelated voters globally.
    pub(crate) dpns_vote_dispatch: DpnsVoteDispatchCoordinator,
    pub(crate) dpns_vote_refresh_permits: tokio::sync::Semaphore,
    /// Held for a whole contest refresh pass, so only one runs at a time: two
    /// at once would each query the contests the other is already reading.
    pub(crate) dpns_contest_refresh_pass: tokio::sync::Mutex<()>,
    /// Runs crash recovery before this context first accepts vote work.
    pub(crate) dpns_vote_recovery: tokio::sync::Mutex<DpnsVoteRecovery>,
    /// Full in-process diagnostics keyed to sanitized durable outcomes.
    dpns_vote_diagnostics: Mutex<DpnsVoteDiagnostics>,
    dpns_vote_diagnostic_sequence: AtomicU64,
    /// Pending wallet selection - set after creating/importing a wallet
    /// so the wallet screen can auto-select the new wallet
    pub(crate) pending_wallet_selection: Mutex<Option<WalletSeedHash>>,
    /// Currently selected HD wallet (persisted across screen navigation)
    pub(crate) selected_wallet_hash: Mutex<Option<WalletSeedHash>>,
    /// Currently selected single key wallet (persisted across screen navigation)
    pub(crate) selected_single_key_hash: Mutex<Option<SingleKeyHash>>,
    /// App-scoped selected identity — the "who am I operating as" choice,
    /// persisted per-network. Primary; the operating wallet is reconciled to it.
    pub(crate) selected_identity_id: Mutex<Option<Identifier>>,
    /// Pending identity selection — set after creating/loading an identity so
    /// the hub adopts it on return (forward-courier, mirrors
    /// `pending_wallet_selection`).
    pub(crate) pending_identity_selection: Mutex<Option<Identifier>>,
    /// Cached fee multiplier permille (1000 = 1x, 2000 = 2x) with the index of
    /// the proved epoch it came from (`None` until one arrives); kept together
    /// so an older epoch never replaces a newer one's multiplier.
    fee_multiplier: Mutex<(Option<EpochIndex>, u64)>,
    /// Frame-safe shielded balance snapshot (credits, summed across all Orchard accounts).
    ///
    /// Written by the Phase-E `on_shielded_sync_completed` event handler from the
    /// upstream `ShieldedSyncManager` 60-second loop; read synchronously in the frame
    /// loop via [`Self::shielded_balance_duffs`].  Starts empty — returns 0 until the
    /// first completed sync delivers a balance.  Must never be written from the frame
    /// loop (Nagatha ruling: no `block_in_place`/`block_on` on the UI thread).
    pub(crate) shielded_balances: Arc<Mutex<std::collections::HashMap<WalletSeedHash, u64>>>,
    /// Frame-safe shielded receive-address snapshot (Bech32m, Orchard account 0).
    ///
    /// The read side of the receive-address bridge: written on the async backend
    /// side by [`Self::cache_shielded_receive_address`] right after the wallet's
    /// Orchard keys are bound, read synchronously in the frame loop via
    /// [`Self::shielded_receive_address`]. Starts empty — the Shielded tab shows
    /// its "not ready yet" copy until a bind completes.
    ///
    /// **Funds safety:** the address is produced by the upstream-owned key slot
    /// (`PlatformWallet::shielded_default_address`), i.e. the same `OrchardKeySet`
    /// that `bind_shielded` registered with the `NetworkShieldedCoordinator` as
    /// the viewing keys it scans with. It is never re-derived DET-side, so a
    /// displayed address is always one the wallet can actually detect notes for.
    /// Evicted on wallet removal so a re-imported seed can never surface a
    /// removed wallet's address. Must never be written from the frame loop
    /// (Nagatha ruling: no `block_in_place`/`block_on` on the UI thread).
    pub(crate) shielded_addresses: Arc<Mutex<std::collections::HashMap<WalletSeedHash, String>>>,
    /// Frame-safe `(last_sync_timestamp, sync_height)` snapshot keyed by
    /// `WalletSeedHash`, written by the coordinator's platform-address sync pass
    /// and read each frame via [`AppContext::platform_sync_info`] to drive the
    /// "Addresses synced" label. Removing a wallet does not evict its entry
    /// (accepted leak; never displayed). Must never be written from
    /// the frame loop.
    pub(crate) platform_sync_cursors:
        Arc<Mutex<std::collections::HashMap<WalletSeedHash, (u64, u64)>>>,
    /// The egui context, stored for use in non-UI code paths (e.g. display_task_result).
    /// Clone is O(1) — egui::Context is Arc-backed and the same instance for the app lifetime.
    egui_ctx: egui::Context,
    /// The wallet seam. Lazily built once `AppState` has wired the
    /// `TaskResult` sender (it lives on `AppState`, not here) — see
    /// [`Self::ensure_wallet_backend`]. `None` until that first call;
    /// wallet/identity task arms degrade to `WalletBackendNotYetWired`
    /// while unset.
    wallet_backend: ArcSwapOption<WalletBackend>,
    /// Serializes the lazy wallet-backend construction so two concurrent
    /// first-tasks cannot both run the expensive `WalletBackend::new` (which
    /// takes an exclusive advisory lock on the persistor file). The
    /// double-checked `ArcSwapOption` read still serves the steady state
    /// lock-free; this `Mutex` is held only across the one-time build.
    wallet_backend_build: tokio::sync::Mutex<()>,
    /// Serialises connection rebuilds ([`Self::reinit_core_client_and_sdk`]):
    /// two rebuilds retargeting the SDK's shared DAPI address list at once
    /// could each remove the other's addresses and leave a mixed or empty
    /// list. The config is read under it, so the last rebuild applies the
    /// newest addresses. Held across the whole rebuild, which never awaits;
    /// taken before any other lock of this context, never under one.
    connection_rebuild: Mutex<()>,
    /// The just-in-time secret prompt host (UI seam). Defaults to
    /// [`NullSecretPrompt`] (headless: no interactive unlock); the GUI installs
    /// an `EguiSecretPromptHost` before the wallet backend is built via
    /// [`Self::install_secret_prompt`]. Read by [`Self::ensure_wallet_backend`]
    /// to construct the backend's `SecretAccess` chokepoint. `Mutex` (not
    /// `ArcSwap`, which needs a `Sized` payload) so the host can be installed
    /// after `AppContext::new` but before the backend reads it; contention is
    /// nil (touched only at install and backend construction).
    secret_prompt: SecretPromptSlot,
    /// The frame loop that takes this context's task reports: progress,
    /// cache notifications and the backend's requests. The wallet backend
    /// keeps the sender it is built with for the life of the context, so it
    /// is never a per-request one: the GUI installs its sender through
    /// [`Self::install_frame_loop`] before any request can reach the context,
    /// and a headless process gets one sink per context from
    /// [`Self::frame_loop_sender`].
    frame_loop: ArcSwapOption<SenderAsync<TaskResult>>,
    /// Whether the preserved legacy `data.db` holds any identity of this
    /// network — the gate on the stranded-key recovery offer, probed at most
    /// once per context by [`Self::has_legacy_identities`]. The legacy file is
    /// a read-only artifact, so one answer holds for the session.
    legacy_identities_present: std::sync::OnceLock<bool>,
}

/// Mutex-guarded slot for the installable secret-prompt host, with an opaque
/// `Debug` (the host is `dyn` and not `Debug`) so [`AppContext`] keeps its
/// derived `Debug`.
struct SecretPromptSlot(Mutex<Arc<dyn SecretPrompt>>);

impl std::fmt::Debug for SecretPromptSlot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SecretPromptSlot")
    }
}

impl AppContext {
    /// Build an isolated provider for a single contract fee payout.
    pub(crate) fn fee_claim_provider(
        &self,
        contract_id: Identifier,
    ) -> Result<SpvProvider, TaskError> {
        Ok(self.spv_context_provider.read()?.for_fee_claim(contract_id))
    }

    /// Shared wallet membership and committed metadata.
    pub fn wallet_context(&self) -> &Arc<WalletContext> {
        &self.wallet_context
    }

    /// The guard serializing every whole-record mutation of `identity_id`:
    /// storing the record, deleting it, and changing its key-protection tier.
    ///
    /// The stored record is written as one whole snapshot, so any two writers
    /// of the same identity are a read-modify-write race — the loser's snapshot
    /// silently reverts the winner's. A multi-step mutation (read → merge →
    /// seal → write) must therefore hold this guard for its whole span; single
    /// writers take it for the write alone, inside
    /// [`insert_local_qualified_identity`](Self::insert_local_qualified_identity),
    /// [`update_local_qualified_identity`](Self::update_local_qualified_identity),
    /// [`set_identity_alias`](Self::set_identity_alias) and
    /// [`delete_local_qualified_identity`](Self::delete_local_qualified_identity),
    /// so coverage does not depend on remembering it at ~20 call sites.
    ///
    /// Lock order is `prepare_gate` → this guard, never the reverse: the
    /// delete and legacy-recovery paths both take the storage-migration mutex
    /// first. Nothing may be held across an `.await`.
    ///
    /// A few UI paths write a record straight from the frame loop (a key add or
    /// remove, an alias rename, removing a node), so they can wait here. That
    /// wait is bounded and cannot deadlock: no holder needs the UI thread to
    /// make progress — the one flow that opens a modal, legacy recovery, takes
    /// this guard only *after* its password prompt has closed — and the longest
    /// holder is a key-protection tier change, whose per-key derivation runs in
    /// the low hundreds of milliseconds. Different identities never contend.
    pub(crate) fn identity_record_lock(&self, identity_id: Identifier) -> Arc<Mutex<()>> {
        // Counted before the caller's blocking acquire, so a test holding the
        // lock learns a background worker reached it rather than merely being
        // slow to start — which elapsed time cannot distinguish. Reported only
        // to the probe the calling thread attached itself to, so a test never
        // sees the suite's other lock traffic.
        #[cfg(test)]
        lock_probe::note_request(lock_probe::LockSite::RecordRequest);
        self.identity_record_locks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .entry(identity_id)
            .or_default()
            .clone()
    }

    pub(crate) fn try_claim_contact_request_action(
        &self,
        request_id: Identifier,
    ) -> Option<ContactRequestActionClaim<'_>> {
        let mut in_flight = self
            .contact_request_actions_in_flight
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !in_flight.insert(request_id) {
            return None;
        }
        Some(ContactRequestActionClaim {
            registry: &self.contact_request_actions_in_flight,
            request_id,
        })
    }

    pub(crate) fn contact_request_action_is_in_flight(&self, request_id: &Identifier) -> bool {
        self.contact_request_actions_in_flight
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains(request_id)
    }

    // The constructor takes the app's foundational dependencies — the shared
    // db, k/v store, and seed vault all have to be opened once and threaded in
    // so every per-network context reuses the same handle (the vault's
    // exclusive advisory lock forbids a second open).
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        data_dir: PathBuf,
        network: Network,
        db: Arc<Database>,
        subtasks: Arc<TaskManager>,
        connection_status: Arc<ConnectionStatus>,
        egui_ctx: egui::Context,
        app_kv: Arc<DetKv>,
        secret_store: Arc<SecretStore>,
        user_role: UserRoleCell,
    ) -> Result<Arc<Self>, NetworkContextError> {
        let config = Config::load_from(&data_dir)?;
        if let Some(source) = config.network_settings_error(network) {
            return Err(NetworkContextError::InvalidSettings {
                network,
                source: source.clone(),
            });
        }

        let network_config = config
            .config_for_network(network)
            .clone()
            .ok_or(NetworkContextError::NotConfigured { network })?;
        let config_lock = Arc::new(RwLock::new(network_config.clone()));

        // Create the SDK context provider; bind to app context later
        // (post construction) due to circularity.
        let spv_provider = SpvProvider::new(network);

        // Parse configured DAPI addresses directly (no auto-discovery at startup)
        let address_list = match &network_config.dapi_addresses {
            Some(addrs) if !addrs.trim().is_empty() => AddressList::from_str(addrs.trim())
                .map_err(|source| NetworkContextError::InvalidDapiAddresses { network, source })?,
            _ => return Err(NetworkContextError::NoDapiAddresses { network }),
        };

        // Default to SPV provider initially; UI can switch backend after
        let sdk = initialize_sdk(address_list, network, spv_provider.clone())
            .map_err(|source| NetworkContextError::Sdk { network, source })?;
        let system_contracts = SystemContractsCache::new(
            SystemContracts::load(sdk.version())
                .map_err(|source| NetworkContextError::SystemContracts { source })?,
        );

        let addr = format!(
            "http://{}:{}",
            network_config.rpc_host(),
            network_config.rpc_port(network)
        );
        let core_client = Self::create_core_rpc_client(
            &addr,
            network,
            &network_config.devnet_name,
            &network_config,
        )
        .map_err(|source| NetworkContextError::CoreClient {
            network,
            source: Box::new(source),
        })?;

        // T-W-01 / T-W-01b: both HD and single-key wallets are now
        // rehydrated from the upstream `SecretStore` + DET k/v sidecars
        // by `WalletBackend::new`, not from the legacy `wallet` /
        // `single_key_wallet` SQLite tables. The wallet context starts
        // empty here and is filled inside `ensure_wallet_backend` (see
        // `WalletBackend::hydrate_context_wallets`).

        // Wallet selection is restored from the per-network wallet k/v
        // store inside `ensure_wallet_backend` once the backend is
        // wired. At `AppContext::new` time the backend does not exist
        // yet, so both selections start as `None` and are populated
        // lazily by the eager backend init in `AppState`.
        let selected_wallet_hash: Option<WalletSeedHash> = None;
        let selected_single_key_hash: Option<SingleKeyHash> = None;

        let app_context = AppContext {
            data_dir,
            network,
            user_role,
            db,
            sdk: ArcSwap::from_pointee(sdk),
            #[cfg(test)]
            proven_protocol_version_for_tests: Default::default(),
            spv_context_provider: spv_provider.into(),
            config: config_lock,
            system_contracts,
            core_client: core_client.into(),
            has_wallet: false.into(),
            identity_autodiscovery_fired: AtomicBool::new(false),
            wallet_search_notices: Mutex::default(),
            identity_loads: Default::default(),
            wallet_context: Arc::new(WalletContext::default()),
            identity_record_locks: Mutex::new(HashMap::new()),
            identity_profile_names: Mutex::default(),
            animations_disabled: AtomicBool::new(false),
            cached_settings: RwLock::new(None),
            pending_dpns_usernames: RwLock::new(Default::default()),
            dpns_candidate_labels: RwLock::new(Default::default()),
            dpns_vote_attention: RwLock::new(Default::default()),
            masternode_list_membership: RwLock::new(None),
            dpns_contests_refreshed_at_ms: std::sync::atomic::AtomicU64::new(0),
            dpns_refresh_dispatched_at_ms: std::sync::atomic::AtomicU64::new(0),
            dpns_vote_progress: RwLock::new(Arc::from(Vec::new())),
            dpns_vote_review_request: std::sync::Mutex::new(None),
            dpns_votes_name_request: std::sync::Mutex::new(None),
            dpns_dismissed_vote_operations: std::sync::Mutex::new(Default::default()),
            app_kv,
            #[cfg(test)]
            det_kv_override: Mutex::new(None),
            secret_store,
            subtasks,
            active_token_balance_refresh: ArcSwapOption::empty(),
            token_creation_acceptance: Default::default(),
            connection_status,
            migration_status: Arc::new(MigrationStatus::new_idle()),
            prepare_gate: tokio::sync::Mutex::new(()),
            storage_prepared: AtomicBool::new(false),
            #[cfg(feature = "testing")]
            test_network_switch_gate: tokio::sync::Mutex::new(()),
            #[cfg(test)]
            test_wallet_backend_hooks: Default::default(),
            #[cfg(test)]
            test_fee_payer_refresh_gate: tokio::sync::Mutex::new(()),
            contact_request_actions_in_flight: Mutex::new(HashSet::new()),
            contact_info_writes: Default::default(),
            dpns_vote_operation_guard: Mutex::new(()),
            dpns_voter_lifecycles: Mutex::default(),
            dpns_vote_dispatch: DpnsVoteDispatchCoordinator::default(),
            dpns_vote_refresh_permits: tokio::sync::Semaphore::new(MAX_CONCURRENT_DPNS_VOTERS),
            dpns_contest_refresh_pass: tokio::sync::Mutex::new(()),
            dpns_vote_state_publications: dpns_vote_state::DpnsVoteStatePublications::default(),
            dpns_vote_recovery: tokio::sync::Mutex::new(DpnsVoteRecovery::default()),
            dpns_vote_diagnostics: Mutex::new(BTreeMap::new()),
            dpns_vote_diagnostic_sequence: AtomicU64::new(0),
            pending_wallet_selection: Mutex::new(None),
            selected_wallet_hash: Mutex::new(selected_wallet_hash),
            selected_single_key_hash: Mutex::new(selected_single_key_hash),
            selected_identity_id: Mutex::new(None),
            pending_identity_selection: Mutex::new(None),
            fee_multiplier: Mutex::new((
                None,
                PlatformFeeEstimator::DEFAULT_FEE_MULTIPLIER_PERMILLE,
            )),
            shielded_balances: Arc::new(Mutex::new(std::collections::HashMap::new())),
            shielded_addresses: Arc::new(Mutex::new(std::collections::HashMap::new())),
            platform_sync_cursors: Arc::new(Mutex::new(std::collections::HashMap::new())),
            egui_ctx,
            wallet_backend: ArcSwapOption::const_empty(),
            wallet_backend_build: tokio::sync::Mutex::new(()),
            connection_rebuild: Mutex::new(()),
            secret_prompt: SecretPromptSlot(Mutex::new(
                Arc::new(NullSecretPrompt) as Arc<dyn SecretPrompt>
            )),
            frame_loop: ArcSwapOption::const_empty(),
            legacy_identities_present: std::sync::OnceLock::new(),
        };

        let app_context = Arc::new(app_context);
        // Bind the SDK context provider. Chain sync is SPV-only (owned by
        // upstream platform-wallet); the SPV provider is the sole SDK
        // quorum/context provider.
        app_context
            .spv_context_provider
            .read()
            .map_err(|_| NetworkContextError::ContextProviderUnavailable { network })?
            .bind_app_context(app_context.clone());

        Ok(app_context)
    }

    /// Force UI animations off for this context, whatever the role — the switch
    /// behind [`AppState::with_animations`](crate::app::AppState::with_animations),
    /// which automated runs use to keep the frame loop still.
    pub fn set_animations_disabled(&self, disabled: bool) {
        self.animations_disabled.store(disabled, Ordering::Relaxed);
    }

    /// Whether UI elements should animate: not while an override is in force, and
    /// not for Power or Developer, whose animation clutters an operator workflow.
    ///
    /// Derived from the shared role on every read rather than mirrored into a field
    /// when the role changes — see the [`animations_disabled`](Self::animations_disabled)
    /// field docs.
    fn animations_enabled(&self) -> bool {
        !self.animations_disabled.load(Ordering::Relaxed)
            && !self.user_role().at_least(UserRole::Power)
    }

    /// The app-global user role (shared across every per-network context).
    pub fn user_role(&self) -> UserRole {
        self.user_role.get()
    }

    /// Set the app-global user role, publishing it to every context that shares
    /// the cell.
    pub fn set_user_role(&self, role: UserRole) {
        self.user_role.set(role);
    }

    /// Whether an experimental feature is currently exposed.
    ///
    /// Compat shim: during the migration window this tracks the old dev-mode
    /// gating (`>= Power`). Once a feature stabilises, its callsite drops the
    /// [`Check::Experimental`](crate::context::feature_gate::Check) check
    /// entirely and it unlocks for every role.
    pub fn experimental_enabled(&self, _feature: ExperimentalFeature) -> bool {
        self.user_role().at_least(UserRole::Power)
    }

    pub fn data_dir(&self) -> &std::path::Path {
        &self.data_dir
    }

    /// Shared app-level k/v store. Cheap clone — `Arc<DetKv>` is `Arc`-backed.
    pub fn app_kv(&self) -> Arc<DetKv> {
        Arc::clone(&self.app_kv)
    }

    /// The per-network DET key/value store, or a typed error when the wallet
    /// backend is not yet initialized. Single accessor shared by every
    /// `context/*_db.rs` module.
    pub(crate) fn det_kv(&self) -> Result<DetKv, TaskError> {
        #[cfg(test)]
        if let Some(kv) = self
            .det_kv_override
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
        {
            return Ok(kv);
        }
        Ok(self.wallet_backend()?.kv())
    }

    #[cfg(test)]
    pub(crate) fn set_det_kv_override_for_test(&self, kv: DetKv) {
        *self
            .det_kv_override
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(kv);
    }

    /// Shared encrypted HD-seed vault. Cheap clone — `Arc<SecretStore>` is
    /// `Arc`-backed. The wallet backend reuses this same handle rather than
    /// opening its own, because the file vault takes an exclusive advisory
    /// lock that a second open would trip.
    pub fn secret_store(&self) -> Arc<SecretStore> {
        Arc::clone(&self.secret_store)
    }

    /// Shared migration-status handle. Cheap to clone — backed by `Arc`.
    /// Readers (the UI hot path) call `.state()` each frame; writers
    /// (the [`MigrationTask`](crate::backend_task::migration::MigrationTask)
    /// orchestrator) call `.set_state()`.
    pub fn migration_status(&self) -> Arc<MigrationStatus> {
        Arc::clone(&self.migration_status)
    }

    /// Open (or create) the shared app k/v store at
    /// `<data_dir>/det-app.sqlite`. Used by every `AppContext::new`
    /// callsite — pass a single `Arc<DetKv>` to all per-network
    /// contexts so they share the same blob.
    pub fn open_app_kv(data_dir: &std::path::Path) -> Result<Arc<DetKv>, TaskError> {
        use platform_wallet_storage::SqlitePersisterConfig;
        crate::app_dir::ensure_data_dir_exists(data_dir)
            .map_err(|source| TaskError::FileSystem { source })?;
        crate::wallet_backend::platform_compatibility::refuse_stores_needing_upgrade_release(
            data_dir,
        )?;
        let path = crate::wallet_backend::app_database_path(data_dir);
        let config = SqlitePersisterConfig::new(path);
        let persister = Arc::new(crate::wallet_backend::platform_compatibility::open(config)?);
        Ok(Arc::new(DetKv::new(persister)))
    }

    /// Open (or create) the shared encrypted seed vault at
    /// `<data_dir>/secrets/det-secrets.pwsvault`. Called once per process and
    /// the resulting `Arc<SecretStore>` is handed to every per-network
    /// `AppContext` and reused by the `WalletBackend` — the file backend holds
    /// an exclusive advisory lock for the handle's lifetime, so a second open
    /// of the same vault would fail with `AlreadyLocked`. The vault is
    /// cross-network: seeds and imported keys are scoped by hash, not chain.
    pub fn open_secret_store(data_dir: &std::path::Path) -> Result<Arc<SecretStore>, TaskError> {
        crate::app_dir::ensure_data_dir_exists(data_dir).map_err(|source| {
            TaskError::from_prepare_environment_error(
                crate::boot::PrepareEnvironmentError::CreateDataFolder {
                    path: data_dir.to_path_buf(),
                    source,
                },
            )
        })?;
        crate::wallet_backend::single_key::open_secret_store(&Self::secret_store_path(data_dir))
            .map(Arc::new)
            .map_err(|source| {
                crate::backend_task::error::vault_error(source, |source| TaskError::SecretStore {
                    source,
                })
            })
    }

    /// Open the shared seed vault with an explicit `passphrase` — the
    /// funds-safe, non-destructive recovery door for a **legacy vault** an
    /// older build sealed with a passphrase. The keyless [`Self::open_secret_store`]
    /// fails such a vault with
    /// [`SecretStoreError::WrongPassphrase`](platform_wallet_storage::secrets::SecretStoreError::WrongPassphrase);
    /// the GUI boot seam re-opens it in place with this. Same vault file, same
    /// `Arc<SecretStore>` contract — it never deletes, recreates, or rekeys
    /// the vault, so wallet seeds are never at risk.
    pub fn open_secret_store_with_passphrase(
        data_dir: &std::path::Path,
        passphrase: platform_wallet_storage::secrets::SecretString,
    ) -> Result<Arc<SecretStore>, TaskError> {
        crate::app_dir::ensure_data_dir_exists(data_dir).map_err(|source| {
            TaskError::from_prepare_environment_error(
                crate::boot::PrepareEnvironmentError::CreateDataFolder {
                    path: data_dir.to_path_buf(),
                    source,
                },
            )
        })?;
        crate::wallet_backend::single_key::open_secret_store_with_passphrase(
            &Self::secret_store_path(data_dir),
            passphrase,
        )
        .map(Arc::new)
        .map_err(|source| {
            crate::backend_task::error::vault_error(source, |source| TaskError::SecretStore {
                source,
            })
        })
    }

    /// Absolute path of the shared seed vault: `<data_dir>/secrets/det-secrets.pwsvault`.
    pub(crate) fn secret_store_path(data_dir: &std::path::Path) -> std::path::PathBuf {
        let mut path = data_dir.to_path_buf();
        path.push("secrets");
        path.push("det-secrets.pwsvault");
        path
    }

    pub fn network(&self) -> Network {
        self.network
    }

    pub fn connection_status(&self) -> &ConnectionStatus {
        &self.connection_status
    }

    pub fn egui_ctx(&self) -> &egui::Context {
        &self.egui_ctx
    }

    /// Get the cached fee multiplier permille (1000 = 1x, 2000 = 2x)
    pub fn fee_multiplier_permille(&self) -> u64 {
        self.fee_multiplier
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .1
    }

    /// Set the cached fee multiplier without an epoch; the next proved epoch replaces it.
    #[cfg(test)]
    pub(crate) fn set_fee_multiplier_permille(&self, multiplier: u64) {
        *self
            .fee_multiplier
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = (None, multiplier);
    }

    /// Cache the fee multiplier of proved epoch `epoch_index` unless a newer
    /// epoch's multiplier is already cached.
    pub(crate) fn set_epoch_fee_multiplier_permille(
        &self,
        epoch_index: EpochIndex,
        multiplier: u64,
    ) {
        let mut cached = self
            .fee_multiplier
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if cached
            .0
            .is_none_or(|cached_index| epoch_index >= cached_index)
        {
            *cached = (Some(epoch_index), multiplier);
        }
    }

    /// Synchronous read of the frame-safe shielded balance for `seed_hash`.
    ///
    /// Returns the total shielded balance in duffs, summed across all Orchard accounts.
    /// Returns `0` if no sync has completed yet (field is empty on cold boot).
    ///
    /// This is the **read side** of the push snapshot; the write side is
    /// `on_shielded_sync_completed` in Phase E.  Safe to call from the egui frame
    /// loop — no blocking I/O, no async (Nagatha ruling).
    pub fn shielded_balance_duffs(&self, seed_hash: &WalletSeedHash) -> u64 {
        use dash_sdk::dpp::balances::credits::CREDITS_PER_DUFF;
        self.shielded_balances
            .lock()
            .ok()
            .and_then(|map| map.get(seed_hash).copied())
            .unwrap_or(0)
            / CREDITS_PER_DUFF
    }

    /// Synchronous, frame-safe reader for the per-wallet shielded balance in
    /// Platform **credits** (the native unit for Platform/Orchard operations).
    /// Returns 0 when no snapshot has been written yet.
    ///
    /// Use this for screens that display or operate on credits (shielded send,
    /// unshield, coin-selection).  For screens that sum Core + Platform +
    /// Shielded in duffs, use [`Self::shielded_balance_duffs`] instead.
    pub fn shielded_balance_credits(&self, seed_hash: &WalletSeedHash) -> u64 {
        self.shielded_balances
            .lock()
            .ok()
            .and_then(|map| map.get(seed_hash).copied())
            .unwrap_or(0)
    }

    /// Synchronous, frame-safe reader for the wallet's shielded receive address
    /// (Bech32m, Orchard account 0). Returns `None` until the wallet's shielded
    /// keys are bound — the Shielded tab renders its "not ready yet" copy then.
    ///
    /// The read side of the push snapshot; the write side is
    /// [`Self::cache_shielded_receive_address`], driven from the JIT bootstrap
    /// once `ensure_shielded_bound` succeeds. Safe to call from the egui frame
    /// loop — no blocking I/O, no async.
    pub fn shielded_receive_address(&self, seed_hash: &WalletSeedHash) -> Option<String> {
        self.shielded_addresses
            .lock()
            .ok()
            .and_then(|map| map.get(seed_hash).cloned())
    }

    /// The wallet's Platform-address balance in **duffs**
    /// ([`crate::model::wallet::Wallet::platform_balance_duffs`]): the
    /// height-pinned figures of its owned platform-payment addresses, so the
    /// total always equals the per-address view. `0` for a wallet not loaded
    /// or never synced.
    ///
    /// Written off the frame loop by the coordinator pass in [`EventBridge`],
    /// spends ([`Self::apply_platform_address_spend`]) and refreshes; read
    /// under the wallet's read lock, which writers hold only for in-memory
    /// map updates, so it is safe to call every frame. A caller already
    /// holding that wallet's guard reads the guard instead: a second read of
    /// a std `RwLock` waits behind a queued writer that waits for the first.
    pub fn platform_balance_duffs(&self, seed_hash: &WalletSeedHash) -> u64 {
        use crate::wallet_backend::poison::RwLockRecover;
        self.wallet_context()
            .hd_wallet(seed_hash)
            .map(|wallet| wallet.read_recover().platform_balance_duffs(self.network))
            .unwrap_or(0)
    }

    /// Synchronous read of the latest platform-address sync cursor
    /// `(last_sync_timestamp, sync_height)` for `seed_hash`, or `None` until at
    /// least one platform-address sync pass has completed for the wallet. The
    /// cursor advances on every successful pass regardless of whether it found
    /// any funded addresses, so `Some` means "a sync pass has completed," not
    /// "funds were found."
    ///
    /// Read side of the same coordinator-push snapshot as
    /// [`platform_balance_duffs`](Self::platform_balance_duffs); the write side
    /// is `on_platform_address_sync_completed` in [`EventBridge`]. Drives the
    /// "Addresses synced" label. Safe to call from the egui frame loop.
    pub fn platform_sync_info(&self, seed_hash: &WalletSeedHash) -> Option<(u64, u64)> {
        self.platform_sync_cursors
            .lock()
            .ok()
            .and_then(|map| map.get(seed_hash).copied())
    }

    /// Drop the cached sync cursor for `seed_hash` so the "Addresses synced"
    /// label reverts to "never synced" — used by the developer "Clear Platform
    /// Addresses" tool after it wipes the in-memory address pools.
    pub fn clear_platform_sync_info(&self, seed_hash: &WalletSeedHash) {
        if let Ok(mut map) = self.platform_sync_cursors.lock() {
            map.remove(seed_hash);
        }
    }

    /// Show a Platform-address spend at once: the per-address entries
    /// platform-wallet committed, applied by height pin so no older result
    /// can undo it. The wallet total is derived from the same figures.
    pub(crate) fn apply_platform_address_spend(
        &self,
        seed_hash: WalletSeedHash,
        entries: Vec<PlatformAddressEntry>,
    ) {
        use crate::wallet_backend::poison::RwLockRecover;
        if let Some(wallet) = self.wallet_context().hd_wallet(&seed_hash) {
            wallet
                .write_recover()
                .apply_platform_address_entries(&entries, self.network);
        }
    }

    /// Show a spend submitted straight through the SDK (address-funded
    /// identity registration) like one platform-wallet sent: its proof is
    /// reconciled in the platform-wallet `prepared` for it at
    /// `proof_height`, then the committed entries go through
    /// [`Self::apply_platform_address_spend`]. Runs after a successful
    /// broadcast, so it never fails.
    pub(crate) async fn record_platform_address_spend_proof(
        &self,
        seed_hash: WalletSeedHash,
        prepared: &crate::wallet_backend::PreparedPlatformSpend,
        address_infos: &dash_sdk::query_types::AddressInfos,
        proof_height: u64,
        context: &'static str,
    ) {
        let entries = prepared
            .reconcile(address_infos, proof_height, context)
            .await;
        self.apply_platform_address_spend(seed_hash, entries);
    }

    /// Warm-start the platform-address UI from persisted upstream state.
    ///
    /// Runs once at boot, after the wallet backend is wired and before the
    /// coordinator's first (network) pass. Seeds the per-address figures
    /// (`platform_address_info`, which the wallet total is derived from) and
    /// the "Addresses synced" cursor (`platform_sync_cursors`), so the whole
    /// platform section renders the last-synced snapshot immediately —
    /// network-independent, with no "never synced" gap on an offline cold
    /// boot. Both are seeded insert-if-absent, so a live figure that already
    /// landed wins.
    pub(crate) fn warm_start_platform_addresses(&self) {
        use crate::wallet_backend::poison::RwLockRecover;
        let Ok(backend) = self.wallet_backend() else {
            return;
        };
        let seeds = backend.persisted_platform_address_warm_start();
        if seeds.is_empty() {
            return;
        }

        for (seed_hash, entries, _) in seeds.iter().filter(|(_, e, _)| !e.is_empty()) {
            if let Some(wallet) = self.wallet_context().hd_wallet(seed_hash) {
                wallet
                    .write_recover()
                    .seed_platform_address_entries(entries, self.network);
            }
        }

        if let Ok(mut cursors) = self.platform_sync_cursors.lock() {
            for (seed_hash, _, cursor) in &seeds {
                if let Some(cursor) = cursor {
                    cursors.entry(*seed_hash).or_insert(*cursor);
                }
            }
        }
    }

    /// A fee estimator for the protocol version the SDK speaks, at the cached
    /// epoch fee multiplier. Use it for every fee estimate.
    pub fn fee_estimator(&self) -> PlatformFeeEstimator {
        PlatformFeeEstimator::new(self.platform_version(), self.fee_multiplier_permille())
    }

    /// A handle on the shared app-global role, for wiring a newly-created
    /// per-network context to the same value (see the field docs).
    pub fn user_role_cell(&self) -> UserRoleCell {
        self.user_role.clone()
    }

    /// Repaints the UI if animations are enabled.
    ///
    /// Called by UI elements that need to trigger a repaint, such as loading spinners or animated icons.
    pub(super) fn repaint_animation(&self, ctx: &Context) {
        if self.animations_enabled() {
            // Request a repaint after a short delay to allow for animations
            ctx.request_repaint_after(ANIMATION_REFRESH_TIME);
        }
    }

    /// The platform version the SDK builds, validates and signs with:
    /// DET's minimum until a proven response ratchets it to the version
    /// the network runs.
    pub fn platform_version(&self) -> &'static PlatformVersion {
        self.sdk.load().version()
    }

    /// The DPNS contract at [`Self::platform_version`].
    pub(crate) fn dpns_contract(&self) -> Arc<DataContract> {
        Arc::clone(&self.system_contracts().dpns)
    }

    /// The withdrawals contract at [`Self::platform_version`].
    pub(crate) fn withdraws_contract(&self) -> Arc<DataContract> {
        Arc::clone(&self.system_contracts().withdrawals)
    }

    /// The DashPay contract at [`Self::platform_version`].
    pub(crate) fn dashpay_contract(&self) -> Arc<DataContract> {
        Arc::clone(&self.system_contracts().dashpay)
    }

    /// The token history contract at [`Self::platform_version`].
    pub(crate) fn token_history_contract(&self) -> Arc<DataContract> {
        Arc::clone(&self.system_contracts().token_history)
    }

    /// The keyword search contract at [`Self::platform_version`].
    pub(crate) fn keyword_search_contract(&self) -> Arc<DataContract> {
        Arc::clone(&self.system_contracts().keyword_search)
    }

    fn system_contracts(&self) -> Arc<SystemContracts> {
        self.system_contracts.get(self.platform_version())
    }

    /// The system contracts exactly as `platform_version` defines them, for a
    /// caller that verifies at a version other than [`Self::platform_version`].
    /// Fails rather than serving another version's contracts.
    pub(crate) fn system_contracts_at(
        &self,
        platform_version: &PlatformVersion,
    ) -> Result<Arc<SystemContracts>, Box<dash_sdk::dpp::ProtocolError>> {
        self.system_contracts.try_get(platform_version)
    }

    /// The current SDK's view of the network's protocol version
    /// ([`dash_sdk::Sdk::protocol_version_info`]): the version proven by a
    /// response whose proof and quorum signature were verified (`None` before
    /// any; a rebuilt connection is a new SDK and starts from `None`), the
    /// version transitions are built at, and whether the proven version is
    /// newer than any this build defines.
    pub fn protocol_version_info(&self) -> ProtocolVersionInfo {
        let sdk = self.sdk.load();
        let info = sdk.protocol_version_info();
        // TEST SEAM: compiled only into `cargo test` builds; every other build
        // returns the SDK's answer unchanged.
        // TODO(upstream): drop once the SDK offers a mock seam for a verified
        // version (https://github.com/dashpay/platform/issues/5622).
        #[cfg(test)]
        let info = self.proven_protocol_version_for_tests.apply(&sdk, info);
        info
    }

    /// Contract signing rules from this network's verified SDK response.
    pub fn contract_signing_scope(
        &self,
    ) -> crate::model::identity_key_usability::SigningScope<'static> {
        crate::model::identity_key_usability::SigningScope::DataContract {
            protocol_version: self.protocol_version_info().verified_version,
        }
    }

    pub fn state_transition_options(&self) -> Option<StateTransitionCreationOptions> {
        // Signing override: only the Developer role may relax the security-level
        // and purpose checks when signing a state transition.
        if self.user_role().at_least(UserRole::Developer) {
            Some(StateTransitionCreationOptions {
                contest_fund: None,
                signing_options: StateTransitionSigningOptions {
                    allow_signing_with_any_security_level: true,
                    allow_signing_with_any_purpose: true,
                },
                batch_feature_version: None,
                method_feature_version: None,
                base_feature_version: None,
                // Signing overrides only. A document action fee agreement is
                // per transition: `backend_task::document` adds it after these
                // options, from the contract the user was shown.
                action_fee_agreement: None,
            })
        } else {
            None
        }
    }

    /// Rebuild the clients immediately and queue a quorum-ready metadata probe.
    pub(crate) async fn rebuild_connection(self: &Arc<Self>) -> Result<(), TaskError> {
        Arc::clone(self).reinit_core_client_and_sdk()?;
        self.queue_platform_protocol_refresh();
        Ok(())
    }

    /// Rebuild both the Dash RPC `core_client` and the `Sdk` using the
    /// updated `NetworkConfig` from `self.config`. The new SDK starts from
    /// nothing learned from the old endpoints except the bans of addresses
    /// that stay.
    ///
    /// The new SDK is built over the old SDK's address list, which is then
    /// moved in place to the configured addresses. Every clone of the old SDK
    /// shares that list, the wallet backend's and the upstream wallet
    /// components' included, so they reach the new addresses too.
    ///
    /// All or nothing: every step that can fail runs before the list moves,
    /// so a failed rebuild leaves the client, the SDK and the list as they
    /// were.
    pub fn reinit_core_client_and_sdk(self: Arc<Self>) -> Result<(), TaskError> {
        let _rebuild = self
            .connection_rebuild
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // 1. Grab a fresh snapshot of your NetworkConfig
        let cfg = {
            let cfg_lock = self.config.read()?;
            cfg_lock.clone()
        };

        // Note: developer_mode is now global and managed separately

        // 2. Rebuild the RPC client with the new credentials (cookie auth first, then user/pass).
        let addr = format!("http://{}:{}", cfg.rpc_host(), cfg.rpc_port(self.network));
        let new_client = Self::create_core_rpc_client(&addr, self.network, &cfg.devnet_name, &cfg)?;

        // 3. Parse DAPI addresses from config and rebuild the SDK
        let address_list = match &cfg.dapi_addresses {
            Some(addrs) if !addrs.trim().is_empty() => AddressList::from_str(addrs.trim())
                .map_err(|source| {
                    crate::backend_task::dapi_discovery::DapiDiscoveryError::InvalidAddresses {
                        source,
                    }
                })?,
            _ => {
                return Err(
                    crate::backend_task::dapi_discovery::DapiDiscoveryError::AddressesRequired {
                        network: self.network,
                    }
                    .into(),
                );
            }
        };

        // One address list per context: the wallet backend, and the upstream
        // wallet components it feeds, hold clones of the SDK they were built
        // with and are never given the new one. So the new SDK is built over
        // the list they share with the current SDK, and that list moves to
        // the new addresses in place, keeping the bans of addresses that stay.
        let shared_addresses = self.sdk.load().address_list().clone();

        // Everything that can fail runs before the list moves, so a failed
        // rebuild leaves every SDK on the old addresses. The SDK is built
        // while the list still holds them; it shares the list, so it follows
        // the move below.
        let provider = self.spv_context_provider.read()?.clone();
        // Like a cold start: DET's minimum (`MIN_PLATFORM_VERSION`), raised by the new
        // connection's first proven response. Nothing learned from the old
        // endpoints is carried over except the bans of addresses that stay.
        let new_sdk = initialize_sdk(shared_addresses.clone(), self.network, provider.clone())
            .map_err(|source| TaskError::SdkInitializationFailed { source })?;
        let mut client_lock = self.core_client.write()?;

        // 4. Nothing below can fail: move the list, swap in the new client
        // and SDK.
        dapi_addresses::retarget_address_list(&shared_addresses, address_list);
        *client_lock = new_client;
        drop(client_lock);
        self.sdk.store(Arc::new(new_sdk));

        // Rebind the provider to hold the new AppContext reference. The
        // clone shares the provider's state, so binding it binds the one the
        // context and the new SDK hold.
        provider.bind_app_context(self.clone());

        Ok(())
    }

    /// Create a Core RPC client for the given URL, trying cookie authentication
    /// first and falling back to user/password credentials.
    fn create_core_rpc_client(
        url: &str,
        network: Network,
        devnet_name: &Option<String>,
        cfg: &NetworkConfig,
    ) -> Result<Client, TaskError> {
        if let Ok(cookie_path) = core_cookie_path(network, devnet_name) {
            if let Ok(client) = Client::new(url, Auth::CookieFile(cookie_path.clone())) {
                return Ok(client);
            }
            tracing::trace!(
                "Cookie auth unavailable at {:?}, using user/pass",
                cookie_path,
            );
        }
        Client::new(
            url,
            Auth::UserPass(
                cfg.core_rpc_user.clone().unwrap_or_default(),
                cfg.core_rpc_password.clone().unwrap_or_default(),
            ),
        )
        .map_err(|e| TaskError::CoreRpc { source: e })
    }

    /// Convert an SDK error to a [`TaskError`], with special handling for
    /// [`dash_sdk::Error::DriveProofError`]: emits a structured tracing event
    /// at target `proof_log` and returns [`TaskError::ProofError`] with the
    /// SDK error preserved as the source.
    ///
    /// All other SDK errors are converted via [`TaskError::from`].
    pub(crate) fn log_drive_proof_error(
        &self,
        e: dash_sdk::Error,
        request_type: RequestType,
    ) -> TaskError {
        TaskError::from_broadcast_sdk_error(e, request_type)
    }

    /// Recovers from a Drive proof error on a contract put/update.
    ///
    /// Logs the proof failure via [`Self::log_drive_proof_error`], notifies the
    /// UI, then re-fetches the contract by id — the transition may have
    /// committed despite the proof error — and persists it through `persist`.
    /// Returns [`BackendTaskSuccessResult::ContractSavedAfterProofError`] when
    /// the contract is found, otherwise the original proof error.
    pub(crate) async fn recover_contract_after_proof_error(
        &self,
        sdk: &Sdk,
        contract_id: Identifier,
        proof_error: dash_sdk::Error,
        sender: &crate::utils::egui_mpsc::SenderAsync<crate::backend_task::TaskResult>,
        persist: impl FnOnce(&Self, &DataContract),
    ) -> Result<crate::backend_task::BackendTaskSuccessResult, TaskError> {
        use crate::backend_task::BackendTaskSuccessResult;
        use crate::backend_task::TaskResult;
        use dash_sdk::platform::Fetch;

        // Give the network time to propagate the block before re-fetching.
        const REFETCH_DELAY_REGTEST: std::time::Duration = std::time::Duration::from_secs(3);
        const REFETCH_DELAY_DEFAULT: std::time::Duration = std::time::Duration::from_secs(10);

        let task_error =
            self.log_drive_proof_error(proof_error, RequestType::BroadcastStateTransition);

        sender
            .send(TaskResult::interim_success(
                self.network,
                BackendTaskSuccessResult::ProofErrorLogged,
            ))
            .await
            .map_err(|_| TaskError::InternalSendError)?;

        let delay = match self.network {
            Network::Regtest => REFETCH_DELAY_REGTEST,
            _ => REFETCH_DELAY_DEFAULT,
        };
        tokio::time::sleep(delay).await;

        if let Ok(Some(contract)) = DataContract::fetch(sdk, contract_id).await {
            persist(self, &contract);
            return Ok(BackendTaskSuccessResult::ContractSavedAfterProofError);
        }

        Err(task_error)
    }

    /// Lazily build the wallet seam, idempotently.
    ///
    /// `WalletBackend::new` is async and needs the `TaskResult` sender, which
    /// lives on `AppState` — so construction cannot happen in `Self::new`.
    /// `AppState` calls this once it has both the context and the sender.
    /// Subsequent calls are no-ops (first writer wins).
    pub async fn ensure_wallet_backend(
        self: &Arc<Self>,
        task_result_sender: crate::utils::egui_mpsc::SenderAsync<crate::backend_task::TaskResult>,
    ) -> Result<(), TaskError> {
        // Fast path: already wired, no lock needed.
        if self.wallet_backend.load().is_some() {
            return Ok(());
        }
        // Serialize construction so concurrent first-tasks do not both run the
        // expensive build (which takes an exclusive advisory lock on the
        // persistor file). Re-check under the guard — a racer may have wired it
        // while we waited.
        let _build_guard = self.wallet_backend_build.lock().await;
        if self.wallet_backend.load().is_some() {
            return Ok(());
        }
        let sdk = std::sync::Arc::new(self.sdk.load().as_ref().clone());
        let backend = WalletBackend::new(
            self,
            sdk,
            Arc::clone(&self.connection_status),
            // The backend reports for the life of the context, whoever wired it.
            task_result_sender.unfiltered(),
            self.secret_prompt(),
        )
        .await?;
        self.wallet_backend.store(Some(Arc::new(backend)));
        drop(_build_guard);
        // Wallet storage is up: apply the retention policy to every database's
        // backups (the newest usable backup of each is always kept).
        self.prune_expired_upgrade_backups_best_effort();
        if let Err(error) = self.refresh_pending_dpns_usernames() {
            tracing::warn!(
                ?error,
                "Pending DPNS username cache could not be warmed from stored contests"
            );
        }
        if let Err(error) = self.refresh_dpns_candidate_labels() {
            tracing::warn!(?error, "DPNS candidate labels could not be loaded");
        }
        self.restore_selected_wallet_from_kv();
        self.restore_selected_identity_from_kv();
        // Render the platform section (per-address tab, total, "Addresses synced"
        // label) from persisted upstream state immediately — network-independent,
        // before the coordinator's first pass, which only fires once a network
        // sync succeeds.
        self.warm_start_platform_addresses();

        // Bootstrap addresses and promote any verified-open seeds into the
        // JIT chokepoint's session cache for the cold-boot path. Signing no
        // longer depends on this — the chokepoint pulls the seed just-in-time
        // from the encrypted vault, and a no-password wallet signs via the
        // unprotected fast-path with no prompt regardless. This runs after the
        // backend is wired and the wallet context's HD registry is populated so address bootstrap
        // has the reconstructed wallets to work from. Idempotent.
        self.bootstrap_loaded_wallets().await;
        Ok(())
    }

    /// Populate the in-memory selected-wallet pointers from the wallet
    /// backend's k/v store. Called from [`Self::ensure_wallet_backend`]
    /// once the backend exists; safe to call again later (idempotent
    /// — re-reads kv and re-validates against currently loaded wallets).
    /// Each pointer is kept only if the referenced wallet is still
    /// loaded for this network, matching the pre-C4 validation step.
    fn restore_selected_wallet_from_kv(&self) {
        let Ok(backend) = self.wallet_backend() else {
            return;
        };
        let selected = backend.get_selected_wallet();

        if let Ok(mut guard) = self.selected_wallet_hash.lock() {
            let candidate = selected
                .hd_wallet_hash
                .filter(|h| self.wallet_context().contains_hd(h));
            *guard = candidate;
        }
        if let Ok(mut guard) = self.selected_single_key_hash.lock() {
            let candidate = selected
                .single_key_hash
                .filter(|h| self.wallet_context().contains_single(h));
            *guard = candidate;
        }
    }

    /// Protocol version a shield from the Core wallet is priced with, as its
    /// number and as the version itself: that of the wallet backend's SDK,
    /// which runs the transfer and can be on a different version than the
    /// app's own SDK once that has been rebuilt. Before the backend is wired
    /// nothing can be sent, and the app's own SDK stands in.
    pub(crate) fn shield_from_core_protocol_version(&self) -> (u32, &'static PlatformVersion) {
        let version_of = |sdk: &Sdk| (sdk.protocol_version_number(), sdk.version());
        match self.wallet_backend() {
            Ok(backend) => version_of(backend.sdk()),
            Err(_) => version_of(&self.sdk.load()),
        }
    }

    /// The wallet seam, or `WalletBackendNotYetWired` if not yet built.
    pub fn wallet_backend(&self) -> Result<Arc<WalletBackend>, TaskError> {
        self.wallet_backend
            .load_full()
            .ok_or(TaskError::WalletBackendNotYetWired)
    }

    /// Install the interactive secret-prompt host (the egui host in the GUI).
    ///
    /// Must be called **before** [`Self::ensure_wallet_backend`] builds the
    /// backend, since that is where the prompt is read into the `SecretAccess`
    /// chokepoint. Headless callers (MCP / CLI) skip this and keep the default
    /// [`NullSecretPrompt`], which surfaces `SecretPromptUnavailable` for any
    /// passphrase-protected scope.
    pub fn install_secret_prompt(&self, prompt: Arc<dyn SecretPrompt>) {
        let mut guard = self
            .secret_prompt
            .0
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        *guard = prompt;
        self.secret_prompt.0.clear_poison();
    }

    /// The currently-installed secret-prompt host. Falls back to the headless
    /// [`NullSecretPrompt`] if the lock is poisoned (a panicked installer can
    /// never strand the backend without a prompt).
    pub fn secret_prompt(&self) -> Arc<dyn SecretPrompt> {
        self.secret_prompt
            .0
            .lock()
            .map(|g| Arc::clone(&g))
            .unwrap_or_else(|_| Arc::new(NullSecretPrompt) as Arc<dyn SecretPrompt>)
    }

    /// Install the frame loop that takes this context's task reports. The GUI
    /// calls this on every context it holds before any request can reach it:
    /// at boot, and in the network switch that creates a context. A later
    /// install replaces the sender for later callers only; the wallet backend
    /// keeps the one it was built with.
    pub fn install_frame_loop(&self, sender: SenderAsync<TaskResult>) {
        self.frame_loop.store(Some(Arc::new(sender.unfiltered())));
    }

    /// The sender to this context's frame loop. Headless callers (MCP, CLI)
    /// pass it to work that reports to a frame loop, such as
    /// [`Self::run_backend_task`]: a context with no frame loop installed gets
    /// a sink that reads and drops reports until shutdown, one per context,
    /// tracked by the task manager so a report never stalls on a full channel
    /// and the sink ends with the process. Must run inside a Tokio runtime.
    pub fn frame_loop_sender(&self) -> SenderAsync<TaskResult> {
        if let Some(sender) = self.frame_loop.load_full() {
            return (*sender).clone();
        }
        let (tx, mut reports) = tokio::sync::mpsc::channel::<TaskResult>(32);
        let sender = SenderAsync::new(tx, self.egui_ctx.clone());
        let cancelled = self.subtasks.cancellation_token.clone();
        let sink = async move {
            loop {
                tokio::select! {
                    biased;
                    _ = cancelled.cancelled() => break,
                    report = reports.recv() => if report.is_none() { break },
                }
            }
        };
        if self.subtasks.spawn_sync("frame-loop-sink", sink).is_err() {
            tracing::debug!("No frame-loop sink after shutdown began; reports will be refused");
        }
        // Another caller may have installed a frame loop meanwhile: the first
        // one wins, as it is the one a backend may already hold. A losing
        // sink ends when its sender drops here.
        let previous = self
            .frame_loop
            .compare_and_swap(&None::<Arc<_>>, Some(Arc::new(sender.clone())));
        match previous.as_ref() {
            Some(installed) => (**installed).clone(),
            None => sender,
        }
    }

    /// Whether this context has a host that can render a human password prompt.
    /// The GUI installs that capability during boot; standalone MCP/CLI contexts
    /// retain the non-interactive default.
    pub fn has_interactive_secret_prompt(&self) -> bool {
        self.secret_prompt().is_interactive()
    }

    /// Persist the per-network selected-wallet pointer to the wallet
    /// backend's k/v store. Logs and swallows the write if the backend
    /// is not yet wired or the kv layer errors — wallet selection is
    /// best-effort persistence (the in-memory mutex in `AppContext`
    /// stays authoritative for the running process).
    pub fn persist_selected_wallet_kv(
        &self,
        hd_wallet_hash: Option<WalletSeedHash>,
        single_key_hash: Option<SingleKeyHash>,
    ) {
        let Ok(backend) = self.wallet_backend() else {
            tracing::debug!("Skipping selected-wallet persist; wallet backend not yet wired");
            return;
        };
        let blob = crate::model::selected_wallet::SelectedWallet {
            hd_wallet_hash,
            single_key_hash,
        };
        if let Err(e) = backend.set_selected_wallet(&blob) {
            tracing::warn!(
                network = ?self.network,
                error = ?e,
                "Failed to persist selected wallet to wallet k/v"
            );
        }
    }

    /// The currently selected HD wallet for this network, if any.
    pub fn selected_wallet_hash(&self) -> Option<WalletSeedHash> {
        self.selected_wallet_hash.lock().ok().and_then(|g| *g)
    }

    /// The app-scoped selected identity for this network, if any.
    pub fn selected_identity_id(&self) -> Option<Identifier> {
        self.selected_identity_id.lock().ok().and_then(|g| *g)
    }

    /// Resolve the active identity every operate-as read uses: the selected
    /// identity when still loaded, else the first loaded identity, else `None`.
    ///
    /// FR-6 boundary (resolution layer): the app-global operate-as identity is
    /// **always** a User identity. The candidate set is filtered to
    /// [`IdentityType::User`] before resolving, so neither the keep-if-loaded
    /// check nor the first-loaded fallback can ever resolve a masternode/evonode
    /// — even when a masternode is the only or first loaded identity, or was
    /// persisted as the selection in a prior session. Masternode/evonode
    /// identities are page-scoped (the Masternodes page), never the app-global
    /// identity.
    pub fn resolve_selected_identity(&self) -> Option<QualifiedIdentity> {
        let identities = self.load_local_qualified_identities().ok()?;
        let user_ids: Vec<Identifier> = identities
            .iter()
            .filter(|qi| qi.identity_type == IdentityType::User)
            .map(|qi| qi.identity.id())
            .collect();
        let chosen = crate::model::selected_identity::resolve_selected(
            self.selected_identity_id(),
            &user_ids,
        )?;
        identities.into_iter().find(|qi| qi.identity.id() == chosen)
    }

    /// In-memory single-key selection (read directly for the persist blob).
    fn current_single_key_hash(&self) -> Option<SingleKeyHash> {
        self.selected_single_key_hash.lock().ok().and_then(|g| *g)
    }

    /// Stored owner, falling back for legacy records to the wallet of the
    /// identity's username signing key, then to the loaded wallet that derives
    /// any of its keys, whatever the key is bound to.
    fn owning_wallet_hash(&self, id: Identifier) -> Option<WalletSeedHash> {
        if let Ok(Some((hash, _))) = self.stored_identity_wallet_link(&id) {
            return Some(hash);
        }
        let identities = self.load_local_qualified_identities().ok()?;
        let qi = identities.into_iter().find(|qi| qi.identity.id() == id)?;
        self.legacy_owner_wallet_hash(&qi)
    }

    /// The wallet that owns a loaded identity: its stored owner, else (legacy
    /// records) the wallet of its username signing key, then the loaded wallet
    /// that derives any of its keys. Not `associated_wallets`, which lists
    /// every loaded wallet.
    pub(crate) fn identity_owner_wallet(&self, qi: &QualifiedIdentity) -> Option<WalletSeedHash> {
        if let Ok(Some((hash, _))) = self.stored_identity_wallet_link(&qi.identity.id()) {
            return Some(hash);
        }
        self.legacy_owner_wallet_hash(qi)
    }

    /// Owner of a legacy record without a stored wallet link.
    fn legacy_owner_wallet_hash(&self, qi: &QualifiedIdentity) -> Option<WalletSeedHash> {
        let wallet = crate::ui::identity::get_selected_wallet(qi, Some(self), None)
            .ok()
            .flatten()
            .or_else(|| {
                qi.identity
                    .public_keys()
                    .values()
                    .find_map(|key| crate::ui::identity::wallet_for_signing_key(qi, Some(key)))
            })?;
        let hash = wallet.read().ok()?.seed_hash();
        Some(hash)
    }

    /// Set the app-scoped selected identity and reconcile the operating wallet
    /// to its owner. Writes both mutexes directly and persists both blobs once;
    /// never calls a sibling setter (no reconciliation recursion — R5). The
    /// wallet write is cosmetic — signing always re-derives from the identity.
    pub fn set_selected_identity(&self, id: Option<Identifier>) {
        if let Ok(mut g) = self.selected_identity_id.lock() {
            *g = id;
        }
        // Reconcile the derived wallet to the identity's owner. A wallet-less
        // (imported-by-id) identity has NO owning wallet, so the pointer must
        // be cleared to `None` — otherwise the breadcrumb wallet pill keeps
        // showing the previous identity's wallet while Home/operate-as use the
        // wallet-less one (the pill and the active identity disagree). Selecting
        // an identity always writes the owner (`None` included); only clearing
        // the identity (`id == None`) leaves the wallet pointer untouched.
        if let Some(id) = id {
            let owner = self.owning_wallet_hash(id);
            if let Ok(mut g) = self.selected_wallet_hash.lock() {
                *g = owner;
            }
            // Setting an HD owner makes that HD wallet active; clear any
            // single-key selection so the store never holds both (SK-first
            // resolution would otherwise show the single-key wallet).
            if owner.is_some()
                && let Ok(mut g) = self.selected_single_key_hash.lock()
            {
                *g = None;
            }
        }
        self.persist_selected_identity_kv(id);
        self.persist_selected_wallet_kv(
            self.selected_wallet_hash(),
            self.current_single_key_hash(),
        );
    }

    /// Set the selected HD wallet and reconcile the active identity to that
    /// wallet's identities (keep-if-owned, else its first identity, else
    /// `None` → picker). Writes both mutexes directly and persists both blobs
    /// once; never calls a sibling setter (R5).
    pub fn set_selected_hd_wallet(&self, hash: Option<WalletSeedHash>) {
        if let Ok(mut g) = self.selected_wallet_hash.lock() {
            *g = hash;
        }
        // An explicit HD pick makes that HD wallet the sole active wallet: clear
        // any single-key selection so the store never holds both (resolution is
        // single-key-first). A `None` (clear-HD) call leaves single-key intact.
        let single_key = if hash.is_some() {
            if let Ok(mut g) = self.selected_single_key_hash.lock() {
                *g = None;
            }
            None
        } else {
            self.current_single_key_hash()
        };
        let reconciled = match hash {
            Some(h) => {
                // FR-6 boundary: reconcile only over the wallet's User identities
                // so a masternode/evonode is never resolved as the app-global
                // identity via this cross-axis wallet-switch side effect.
                let ids: Vec<Identifier> = self
                    .load_local_qualified_identities_for_wallet(&h)
                    .map(|v| {
                        v.iter()
                            .filter(|qi| qi.identity_type == IdentityType::User)
                            .map(|qi| qi.identity.id())
                            .collect()
                    })
                    .unwrap_or_default();
                crate::model::selected_identity::resolve_selected(self.selected_identity_id(), &ids)
            }
            None => None,
        };
        if let Ok(mut g) = self.selected_identity_id.lock() {
            *g = reconciled;
        }
        self.persist_selected_wallet_kv(hash, single_key);
        self.persist_selected_identity_kv(reconciled);
    }

    /// Set the selected single-key wallet and persist. Single-key wallets own
    /// no identities, so there is no identity to reconcile; this also closes
    /// the pre-existing single-key persist gap (R10).
    pub fn set_selected_single_key_wallet(&self, hash: Option<SingleKeyHash>) {
        if let Ok(mut g) = self.selected_single_key_hash.lock() {
            *g = hash;
        }
        // Mirror of `set_selected_hd_wallet`: an explicit single-key pick clears
        // the HD hash so the store never holds both; clearing (`None`) leaves HD
        // intact. Keeps the invariant self-enforcing regardless of caller.
        let hd = if hash.is_some() {
            if let Ok(mut g) = self.selected_wallet_hash.lock() {
                *g = None;
            }
            None
        } else {
            self.selected_wallet_hash()
        };
        self.persist_selected_wallet_kv(hd, hash);
    }

    /// Stage an identity to become active when the hub is next shown — set
    /// after creating/loading an identity. Forward-courier; mirrors
    /// `pending_wallet_selection`.
    pub fn set_pending_identity_selection(&self, id: Identifier) {
        if let Ok(mut g) = self.pending_identity_selection.lock() {
            *g = Some(id);
        }
    }

    /// Take any staged pending identity selection, clearing it.
    pub fn take_pending_identity_selection(&self) -> Option<Identifier> {
        self.pending_identity_selection
            .lock()
            .ok()
            .and_then(|mut g| g.take())
    }

    /// Persist the per-network selected-identity pointer. Best-effort, mirrors
    /// [`Self::persist_selected_wallet_kv`]; the in-memory mutex stays
    /// authoritative for the running process.
    pub fn persist_selected_identity_kv(&self, id: Option<Identifier>) {
        let Ok(backend) = self.wallet_backend() else {
            tracing::debug!("Skipping selected-identity persist; wallet backend not yet wired");
            return;
        };
        let blob = crate::model::selected_identity::SelectedIdentity { identity_id: id };
        if let Err(e) = backend.set_selected_identity(&blob) {
            tracing::warn!(
                network = ?self.network,
                error = ?e,
                "Failed to persist selected identity to wallet k/v"
            );
        }
    }

    /// Populate the in-memory selected-identity pointer from the wallet
    /// backend's k/v store, keeping it only if the identity is still loaded for
    /// this network. Called from [`Self::ensure_wallet_backend`] after the
    /// wallet pointers are restored; idempotent.
    fn restore_selected_identity_from_kv(&self) {
        let Ok(backend) = self.wallet_backend() else {
            return;
        };
        let stored = backend.get_selected_identity().identity_id;
        // FR-6 one-time sanitization: masternodes were Hub-pickable in prior
        // sessions, so a persisted `selected_identity_id` may point at a
        // masternode/evonode. The app-global identity must always be a User
        // identity, so keep the persisted selection only if it is a still-loaded
        // User identity — otherwise clear it (the count-based hub default takes
        // over). In-memory only, matching the non-destructive restore contract:
        // a transient empty load leaves the KV blob untouched for the next pass.
        let user_ids: Vec<Identifier> = self
            .load_local_qualified_identities()
            .map(|v| {
                v.iter()
                    .filter(|qi| qi.identity_type == IdentityType::User)
                    .map(|qi| qi.identity.id())
                    .collect()
            })
            .unwrap_or_default();
        let kept = crate::model::selected_identity::keep_if_loaded(stored, &user_ids);
        if let Ok(mut g) = self.selected_identity_id.lock() {
            *g = kept;
        }
    }

    /// Confirmed / unconfirmed / total chain balance for an HD wallet, read
    /// from the display-only `WalletBackend` snapshot (P4a). Pre-first-sync
    /// (or backend not yet wired) yields a zeroed balance, which callers
    /// render as the existing "syncing" state.
    ///
    /// DISPLAY-ONLY: this never participates in coin selection — spending
    /// goes through `WalletBackend::send_payment` /
    /// `create_asset_lock_proof` (A04 fund-safety gate).
    pub fn snapshot_balance(&self, seed_hash: &WalletSeedHash) -> DetWalletBalance {
        self.wallet_backend()
            .map(|wb| wb.wallet_balance(seed_hash))
            .unwrap_or_default()
    }

    /// Monotonic generation of the event-pushed snapshot for one wallet.
    pub fn snapshot_generation(&self, seed_hash: &WalletSeedHash) -> u64 {
        self.wallet_backend()
            .map(|wb| wb.wallet_snapshot_generation(seed_hash))
            .unwrap_or_default()
    }

    /// Snapshot generation, exact builder-input composition, and its revision.
    pub fn asset_lock_probe_snapshot(
        &self,
        seed_hash: &WalletSeedHash,
    ) -> (u64, crate::wallet_backend::AssetLockInputState, u64) {
        self.wallet_backend()
            .map(|wallet_backend| wallet_backend.asset_lock_probe_snapshot(seed_hash))
            .unwrap_or_default()
    }

    /// The revision a Core send Max quote is made against; see
    /// [`crate::wallet_backend::WalletBackend::core_send_quote_revision`].
    pub fn core_send_quote_revision(&self, seed_hash: &WalletSeedHash) -> u64 {
        self.wallet_backend()
            .map(|wallet_backend| wallet_backend.core_send_quote_revision(seed_hash))
            .unwrap_or_default()
    }

    /// The shield-in-flight part of a shield-from-Platform Max quote key; see
    /// [`crate::wallet_backend::WalletBackend::platform_shield_quote_revision`].
    pub fn platform_shield_quote_revision(&self, seed_hash: &WalletSeedHash) -> u64 {
        self.wallet_backend()
            .map(|wallet_backend| wallet_backend.platform_shield_quote_revision(seed_hash))
            .unwrap_or_default()
    }

    /// Number of UTXOs in the wallet's display snapshot, in every account.
    /// Sizes the Core fee a wallet deposit is asked to bring on top.
    ///
    /// DISPLAY-ONLY: like the other snapshot reads, this never drives coin
    /// selection or a Max amount — those come from the backend builder.
    pub fn snapshot_utxo_count(&self, seed_hash: &WalletSeedHash) -> usize {
        self.wallet_backend()
            .map(|wb| wb.utxo_count(seed_hash))
            .unwrap_or(0)
    }

    /// Fee, in duffs, shown for a pooled Core payment of `amount_duffs` to a
    /// `destination` script, never below what the build charges. `quote` is
    /// the quoted Max for the same destination and what it was proven
    /// against; without it, the coins the snapshot counts stand in.
    pub fn snapshot_core_payment_fee_duffs(
        &self,
        seed_hash: &WalletSeedHash,
        destination: crate::model::spend_limit::CoreDestinationScript,
        amount_duffs: u64,
        quote: Option<(u64, crate::model::spend_limit::CoreSendQuoteFee)>,
    ) -> u64 {
        crate::model::fee_estimation::estimate_core_payment_fee_duffs(
            destination,
            amount_duffs,
            quote,
            self.snapshot_core_send_input_count(seed_hash),
        )
    }

    /// Fee, in duffs, shown for a pooled Core payment of `amount_duffs` in
    /// total to `output_count` recipients, never below what the build charges.
    /// Without a `quote`, the coins the snapshot counts stand in.
    pub fn snapshot_core_several_outputs_fee_duffs(
        &self,
        seed_hash: &WalletSeedHash,
        output_count: usize,
        amount_duffs: u64,
        quote: Option<crate::model::spend_limit::CoreSendQuoteFee>,
    ) -> u64 {
        crate::model::fee_estimation::estimate_core_several_outputs_fee_duffs(
            output_count,
            amount_duffs,
            quote,
            self.snapshot_core_send_input_count(seed_hash),
        )
    }

    /// How many coins a pooled Core send of the whole balance spends, from
    /// the wallet's snapshot.
    pub fn snapshot_core_send_input_count(&self, seed_hash: &WalletSeedHash) -> usize {
        self.wallet_backend()
            .map(|wb| wb.core_send_input_count(seed_hash))
            .unwrap_or(0)
    }

    /// Whether the wallet's snapshot shows any confirmed or unconfirmed
    /// funds. Replaces the legacy `Wallet::has_balance` predicate.
    pub fn snapshot_has_balance(&self, seed_hash: &WalletSeedHash) -> bool {
        let b = self.snapshot_balance(seed_hash);
        b.confirmed > 0 || b.unconfirmed > 0
    }

    /// UTXO-derived per-address balances from the snapshot (P4a). Replaces
    /// reads of the legacy `Wallet::address_balances` map.
    pub fn snapshot_address_balances(
        &self,
        seed_hash: &WalletSeedHash,
    ) -> std::collections::BTreeMap<dash_sdk::dpp::dashcore::Address, u64> {
        self.wallet_backend()
            .map(|wb| wb.address_balances(seed_hash))
            .unwrap_or_default()
    }

    /// Authoritative per-address derivation paths from the snapshot: every
    /// address the upstream wallet generated, across its Core-chain accounts and
    /// the DIP-17 platform-payment pool. The set an address autocomplete may
    /// offer from — it can never surface an address upstream does not watch.
    pub fn snapshot_address_paths(
        &self,
        seed_hash: &WalletSeedHash,
    ) -> std::collections::BTreeMap<
        dash_sdk::dpp::dashcore::Address,
        dash_sdk::dpp::key_wallet::bip32::DerivationPath,
    > {
        self.wallet_backend()
            .map(|wb| wb.address_paths(seed_hash))
            .unwrap_or_default()
    }
}

/// Test-only accessors for fields that are normally `pub(crate)`.
#[cfg(any(test, feature = "testing"))]
impl AppContext {
    /// Returns a clone of the current SDK instance.
    pub fn sdk(&self) -> Sdk {
        self.sdk.load().as_ref().clone()
    }

    /// Returns a reference to the database.
    pub fn db(&self) -> &Arc<Database> {
        &self.db
    }

    /// Returns the DashPay contract identifier.
    pub fn dashpay_contract_id(&self) -> Identifier {
        self.dashpay_contract().id()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wallet_backend::{
        app_database_path, platform_compatibility::seed_pinned_pr_history, wallet_database_path,
    };
    use platform_wallet_storage::{SqlitePersister, SqlitePersisterConfig};
    use std::path::Path;

    /// A file's bytes and modification time, `None` when it does not exist.
    type FileState = Option<(Vec<u8>, std::time::SystemTime)>;

    /// The app database's file and its sidecars, as they are on disk.
    fn app_database_state(data_dir: &Path) -> [FileState; 4] {
        let app_database = app_database_path(data_dir);
        ["", "-wal", "-shm", "-journal"].map(|suffix| {
            let mut path = app_database.as_os_str().to_owned();
            path.push(suffix);
            match std::fs::read(&path) {
                Ok(bytes) => {
                    let modified = std::fs::metadata(&path)
                        .and_then(|metadata| metadata.modified())
                        .expect("modification time");
                    Some((bytes, modified))
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
                Err(error) => panic!("could not snapshot {path:?}: {error}"),
            }
        })
    }

    fn seed_app_database_with_pending_migration(data_dir: &Path) {
        drop(AppContext::open_app_kv(data_dir).expect("create the app database"));
        // Rewind the additive Platform V025 migration to leave a valid V024 schema.
        rusqlite::Connection::open(app_database_path(data_dir))
            .expect("open the app database")
            .execute_batch(
                "DROP TABLE platform_p2pqkh_addresses;
                 DELETE FROM refinery_schema_history WHERE version = 25;",
            )
            .expect("rewind migration V025");
    }

    fn seed_current_network_store(store: &Path) {
        drop(
            SqlitePersister::open(SqlitePersisterConfig::new(store))
                .expect("create a current network store"),
        );
    }

    /// Startup refuses when the pinned-lineage check cannot read a network
    /// store, naming that store, and leaves the app database untouched:
    /// opening it migrates it past what the upgrade release can read, which
    /// would strand that store if it is on the pinned lineage.
    #[cfg(unix)]
    fn assert_unreadable_store_stops_startup(data_dir: &Path, store: &Path) -> TaskError {
        let before = app_database_state(data_dir);

        let Err(error) = AppContext::open_app_kv(data_dir) else {
            panic!("an unreadable store must stop startup");
        };

        assert!(
            matches!(&error, TaskError::WalletDataCheckFailed { database, .. } if database == store),
            "{error:?}"
        );
        assert_eq!(app_database_state(data_dir), before);
        error
    }

    #[test]
    fn an_unblocked_startup_migrates_the_app_database() {
        let dir = tempfile::tempdir().expect("tempdir");
        seed_app_database_with_pending_migration(dir.path());
        seed_current_network_store(&wallet_database_path(dir.path(), Network::Testnet));
        let before = app_database_state(dir.path());

        drop(AppContext::open_app_kv(dir.path()).expect("migrate the app database"));

        assert_ne!(app_database_state(dir.path()), before);
        let version: i64 = rusqlite::Connection::open(app_database_path(dir.path()))
            .expect("open the migrated database")
            .query_row(
                "SELECT version FROM refinery_schema_history WHERE version = 25",
                [],
                |row| row.get(0),
            )
            .expect("migration V025 was applied");
        assert_eq!(version, 25);
    }

    #[test]
    fn pinned_lineage_corrupt_store_stops_startup_with_recovery_advice() {
        let dir = tempfile::tempdir().expect("tempdir");
        seed_app_database_with_pending_migration(dir.path());
        let store = wallet_database_path(dir.path(), Network::Testnet);
        std::fs::write(&store, b"not a database").expect("write the store");
        let before = app_database_state(dir.path());
        let error = AppContext::open_app_kv(dir.path()).expect_err("corrupt store stops startup");
        assert!(
            matches!(&error, TaskError::WalletDataCheckCorrupt { database, source }
                if database == &store && source.sqlite_error_code() == Some(rusqlite::ErrorCode::NotADatabase)),
            "{error:?}"
        );
        let message = error.to_string();
        assert!(message.contains(store.to_str().unwrap()), "{message}");
        assert!(message.contains("damaged"), "{message}");
        assert!(message.contains("back up"), "{message}");
        assert!(
            message.contains("original file name and location, with its own matching files"),
            "{message}"
        );
        assert!(message.contains("confirmed"), "{message}");
        assert!(
            message.contains("delete the damaged file manually"),
            "{message}"
        );
        assert!(message.contains("only on this device"), "{message}");
        assert!(
            message.contains("every identity private key you entered or generated yourself"),
            "{message}"
        );
        assert!(
            message
                .contains("including keys you added later to identities created from your wallets"),
            "{message}"
        );
        assert!(
            message.contains(
                "Such a copy may be out of date or unusable. If you have no working backup"
            ),
            "{message}"
        );
        assert!(
            message.contains("in the backups/auto folder of the data folder or next to the file"),
            "{message}"
        );
        assert!(crate::backend_task::is_terminal_storage_open_error(&error));
        assert_eq!(std::fs::read(&store).unwrap(), b"not a database");
        assert_eq!(app_database_state(dir.path()), before);
    }

    #[test]
    fn pinned_lineage_corrupt_app_database_names_local_data_at_risk() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = app_database_path(dir.path());
        std::fs::write(&store, b"not a database").expect("write the app database");

        let error =
            AppContext::open_app_kv(dir.path()).expect_err("corrupt app database stops startup");
        assert!(
            matches!(&error, TaskError::AppDataCheckCorrupt { database, .. } if database == &store),
            "{error:?}"
        );
        let message = error.to_string();
        assert!(message.contains(store.to_str().unwrap()), "{message}");
        assert!(message.contains("wallet names"), "{message}");
        assert!(
            message.contains("recovery phrases for your wallets"),
            "{message}"
        );
        assert!(
            message.contains("copies of any private keys you imported"),
            "{message}"
        );
        assert!(message.contains("the network cannot restore"), "{message}");
        assert!(
            message.contains(
                "Such a copy may be out of date or unusable. If you have no working backup"
            ),
            "{message}"
        );
        assert!(
            message.contains("in the backups/auto folder of the data folder or next to the file"),
            "{message}"
        );
        assert_eq!(std::fs::read(&store).unwrap(), b"not a database");
    }

    #[cfg(unix)]
    #[test]
    fn a_store_the_app_may_not_read_stops_startup() {
        use std::io::ErrorKind;
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().expect("tempdir");
        seed_app_database_with_pending_migration(dir.path());
        let store = wallet_database_path(dir.path(), Network::Testnet);
        seed_pinned_pr_history(&store).expect("create a pinned network store");
        std::fs::set_permissions(&store, std::fs::Permissions::from_mode(0o000))
            .expect("deny reading the store");
        let Err(error) = std::fs::File::open(&store) else {
            eprintln!("skipped: file modes do not deny reads for this process");
            return;
        };
        assert_eq!(error.kind(), ErrorKind::PermissionDenied);
        let message = assert_unreadable_store_stops_startup(dir.path(), &store).to_string();
        assert!(
            message.contains("permission to open this file"),
            "{message}"
        );
        assert!(
            message.ends_with("then start Dash Evo Tool again."),
            "{message}"
        );
    }

    #[cfg(unix)]
    fn assert_inaccessible_store_metadata_stops_startup(sidecar: Option<&str>) {
        use crate::backend_task::error::WalletDataCheckError;
        use std::io::ErrorKind;
        use std::os::unix::fs::{PermissionsExt, symlink};
        let dir = tempfile::tempdir().expect("tempdir");
        seed_app_database_with_pending_migration(dir.path());
        let store = wallet_database_path(dir.path(), Network::Testnet);
        let hidden = dir.path().join("hidden");
        std::fs::create_dir(&hidden).expect("create the store's parent");
        let target = hidden.join("inaccessible");
        let inaccessible_path = if let Some(extension) = sidecar {
            seed_current_network_store(&store);
            std::fs::write(&target, []).expect("create the sidecar");
            store.with_extension(extension)
        } else {
            seed_pinned_pr_history(&target).expect("create a pinned network store");
            store.clone()
        };
        symlink(target, &inaccessible_path).expect("link through an inaccessible directory");
        let before = app_database_state(dir.path());
        std::fs::set_permissions(&hidden, std::fs::Permissions::from_mode(0o600))
            .expect("deny traversal to the store");
        let metadata = std::fs::metadata(&inaccessible_path);
        let result = metadata
            .is_err()
            .then(|| AppContext::open_app_kv(dir.path()));
        std::fs::set_permissions(&hidden, std::fs::Permissions::from_mode(0o700))
            .expect("restore traversal");
        let Err(error) = metadata else {
            eprintln!("skipped: directory modes do not deny traversal for this process");
            return;
        };
        assert_eq!(error.kind(), ErrorKind::PermissionDenied);
        let error = result
            .expect("startup was attempted")
            .expect_err("a store with inaccessible metadata must stop startup");
        assert!(
            matches!(&error, TaskError::WalletDataCheckFailed {
                database,
                source: WalletDataCheckError::Metadata { path, source },
            } if *database == store && *path == inaccessible_path && source.kind() == ErrorKind::PermissionDenied),
            "{error:?}"
        );
        assert_eq!(app_database_state(dir.path()), before);
    }

    #[cfg(unix)]
    #[test]
    fn inaccessible_pinned_store_metadata_stops_startup() {
        assert_inaccessible_store_metadata_stops_startup(None);
    }

    #[cfg(unix)]
    #[test]
    fn inaccessible_wal_metadata_stops_startup() {
        assert_inaccessible_store_metadata_stops_startup(Some("sqlite-wal"));
    }

    #[cfg(unix)]
    #[test]
    fn inaccessible_rollback_journal_metadata_stops_startup() {
        assert_inaccessible_store_metadata_stops_startup(Some("sqlite-journal"));
    }

    #[test]
    fn pinned_lineage_hot_journal_restores_committed_history_before_startup() {
        let dir = tempfile::tempdir().expect("tempdir");
        seed_app_database_with_pending_migration(dir.path());
        let source = dir.path().join("source.sqlite");
        seed_pinned_pr_history(&source).expect("create a pinned network store");
        let committed = std::fs::read(&source).expect("read the committed store");
        let writer = rusqlite::Connection::open(&source).expect("open the pinned store");
        writer
            .execute_batch(
                "PRAGMA journal_mode = DELETE;
                 PRAGMA synchronous = FULL;
                 BEGIN EXCLUSIVE;
                 DELETE FROM refinery_schema_history WHERE version = 14;",
            )
            .expect("change the pinned history in an uncommitted transaction");
        writer.cache_flush().expect("spill the change to disk");

        // Copy the transaction's files to simulate an interrupted writer with no locks.
        let store = wallet_database_path(dir.path(), Network::Testnet);
        let journal = store.with_extension("sqlite-journal");
        std::fs::copy(&source, &store).expect("copy the store with spilled pages");
        std::fs::copy(source.with_extension("sqlite-journal"), &journal)
            .expect("copy the rollback journal");
        writer
            .execute_batch("ROLLBACK")
            .expect("clean up the source transaction");

        let before = app_database_state(dir.path());
        let error = AppContext::open_app_kv(dir.path())
            .expect_err("the recovered pinned lineage must stop startup");
        assert!(
            matches!(&error, TaskError::WalletDataNeedsUpgradeRelease { networks }
                if networks.0 == [Network::Testnet]),
            "{error:?}"
        );
        assert_eq!(app_database_state(dir.path()), before);
        assert_eq!(
            std::fs::read(&store).expect("read the recovered store"),
            committed
        );
        assert!(!journal.exists(), "SQLite completed recovery");
    }

    /// Ordering: a coordinator pass that started before a spend but is
    /// applied after it must not bring back the pre-spend balance, in the
    /// address figure or the wallet total.
    #[test]
    fn a_pass_older_than_a_spend_does_not_undo_it() {
        use crate::model::wallet::{PlatformAddressEntry, Wallet};
        use dash_sdk::dpp::dashcore::Network;
        use dash_sdk::dpp::key_wallet::PlatformP2PKHAddress;

        let dir = tempfile::tempdir().expect("tempdir");
        let ctx = crate::context::test_support::test_app_context(dir.path());
        let seed = rand::random::<[u8; 64]>();
        let mut wallet = Wallet::new_from_seed(seed, Network::Testnet, None, None).expect("wallet");
        let address = wallet
            .generate_platform_receive_address_with_seed(&seed, Network::Testnet)
            .expect("platform address");
        let dash_sdk::dpp::address_funds::PlatformAddress::P2pkh(hash) =
            dash_sdk::dpp::address_funds::PlatformAddress::try_from(address).expect("p2pkh")
        else {
            panic!("p2pkh address expected");
        };
        let seed_hash = wallet.seed_hash();
        let wallet = Arc::new(std::sync::RwLock::new(wallet));
        ctx.wallet_context()
            .insert_test_wallet(seed_hash, Arc::clone(&wallet));
        let entry = |balance: u64, nonce: u32, as_of_height: u64| PlatformAddressEntry {
            hash,
            balance,
            nonce,
            account: 0,
            index: Some(0),
            as_of_height,
        };

        ctx.apply_platform_address_spend(seed_hash, vec![entry(41_000, 3, 500)]);
        assert_eq!(
            ctx.platform_balance_duffs(&seed_hash),
            41,
            "the total follows the spend"
        );

        // The bridge applies the entries of a pass started before the spend.
        wallet
            .write()
            .expect("wallet")
            .apply_platform_address_entries(&[entry(80_000, 2, 400)], Network::Testnet);

        assert_eq!(ctx.platform_balance_duffs(&seed_hash), 41);
        let address = PlatformP2PKHAddress::new(hash).to_address(Network::Testnet);
        let wallet = wallet.read().expect("wallet");
        let info = wallet
            .get_platform_address_info(&address)
            .expect("address info");
        assert_eq!((info.balance, info.nonce), (41_000, 3));
    }

    /// A spend still reaches the wallet when its lock was poisoned by an
    /// earlier panic, as a coordinator pass does.
    #[test]
    fn a_spend_reaches_a_wallet_with_a_poisoned_lock() {
        use crate::model::wallet::{PlatformAddressEntry, Wallet};
        use dash_sdk::dpp::dashcore::Network;

        let dir = tempfile::tempdir().expect("tempdir");
        let ctx = crate::context::test_support::test_app_context(dir.path());
        let seed = crate::test_support::keys::seed();
        let mut wallet = Wallet::new_from_seed(seed, Network::Testnet, None, None).expect("wallet");
        let address = wallet
            .generate_platform_receive_address_with_seed(&seed, Network::Testnet)
            .expect("platform address");
        let dash_sdk::dpp::address_funds::PlatformAddress::P2pkh(hash) =
            dash_sdk::dpp::address_funds::PlatformAddress::try_from(address).expect("p2pkh")
        else {
            panic!("p2pkh address expected");
        };
        let seed_hash = wallet.seed_hash();
        let wallet = Arc::new(std::sync::RwLock::new(wallet));
        ctx.wallet_context()
            .insert_test_wallet(seed_hash, Arc::clone(&wallet));
        let poisoner = Arc::clone(&wallet);
        let _ = std::thread::spawn(move || {
            let _guard = poisoner.write().expect("wallet");
            panic!("poison the wallet lock");
        })
        .join();
        assert!(wallet.is_poisoned());

        ctx.apply_platform_address_spend(
            seed_hash,
            vec![PlatformAddressEntry {
                hash,
                balance: 41_000,
                nonce: 3,
                account: 0,
                index: Some(0),
                as_of_height: 500,
            }],
        );
        assert_eq!(ctx.platform_balance_duffs(&seed_hash), 41);
    }

    /// Two spends completing out of order: the older result arriving last
    /// changes neither the address nor the wallet total.
    #[test]
    fn an_older_spend_applied_last_does_not_undo_a_newer_one() {
        use crate::model::wallet::{PlatformAddressEntry, Wallet};
        use dash_sdk::dpp::dashcore::Network;

        let dir = tempfile::tempdir().expect("tempdir");
        let ctx = crate::context::test_support::test_app_context(dir.path());
        let seed = rand::random::<[u8; 64]>();
        let mut wallet = Wallet::new_from_seed(seed, Network::Testnet, None, None).expect("wallet");
        let address = wallet
            .generate_platform_receive_address_with_seed(&seed, Network::Testnet)
            .expect("platform address");
        let dash_sdk::dpp::address_funds::PlatformAddress::P2pkh(hash) =
            dash_sdk::dpp::address_funds::PlatformAddress::try_from(address.clone())
                .expect("p2pkh")
        else {
            panic!("p2pkh address expected");
        };
        let seed_hash = wallet.seed_hash();
        let wallet = Arc::new(std::sync::RwLock::new(wallet));
        ctx.wallet_context()
            .insert_test_wallet(seed_hash, Arc::clone(&wallet));
        let spend = |balance: u64, nonce: u32, as_of_height: u64| {
            vec![PlatformAddressEntry {
                hash,
                balance,
                nonce,
                account: 0,
                index: Some(0),
                as_of_height,
            }]
        };

        ctx.apply_platform_address_spend(seed_hash, spend(30_000, 4, 600));
        ctx.apply_platform_address_spend(seed_hash, spend(41_000, 3, 500));

        assert_eq!(ctx.platform_balance_duffs(&seed_hash), 30);
        ctx.apply_platform_address_spend(seed_hash, spend(80_000, 3, 600));
        assert_eq!(ctx.platform_balance_duffs(&seed_hash), 30);
        wallet
            .write()
            .expect("wallet")
            .apply_platform_address_entries(&spend(80_000, 3, 600), Network::Testnet);
        assert_eq!(ctx.platform_balance_duffs(&seed_hash), 30);
        let wallet = wallet.read().expect("wallet");
        let info = wallet
            .get_platform_address_info(&address)
            .expect("address info");
        assert_eq!((info.balance, info.nonce), (30_000, 4));
    }

    #[cfg(unix)]
    #[test]
    fn vault_access_denied_keeps_permission_advice_for_both_open_modes() {
        if !crate::test_support::file_modes_deny_access() {
            eprintln!("skipped: file modes do not deny this process access");
            return;
        }
        use platform_wallet_storage::secrets::{SecretStoreError, SecretString};
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().expect("tempdir");
        drop(AppContext::open_secret_store(dir.path()).expect("create vault"));
        let path = AppContext::secret_store_path(dir.path());
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).expect("deny read");
        let keyless = AppContext::open_secret_store(dir.path()).err();
        let keyed = AppContext::open_secret_store_with_passphrase(
            dir.path(),
            SecretString::new(hex::encode(crate::test_support::keys::secret_bytes())),
        )
        .err();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).expect("restore");
        for error in [keyless, keyed] {
            let error = error.expect("opening a denied vault must fail");
            assert!(
                matches!(&error, TaskError::SecretStoreAccessDenied { source }
                if matches!(source.as_ref(), SecretStoreError::Io(io)
                    if io.source.kind() == std::io::ErrorKind::PermissionDenied)),
                "{error:?}"
            );
            assert!(
                error.to_string().contains("permission to change"),
                "{error}"
            );
            assert!(!error.to_string().contains("other copy"), "{error}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn vault_open_reports_denied_data_folder_before_vault_preparation() {
        if !crate::test_support::file_modes_deny_access() {
            eprintln!("skipped: file modes do not deny this process access");
            return;
        }
        use platform_wallet_storage::secrets::SecretString;
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().expect("tempdir");
        let parent = dir.path().join("parent");
        std::fs::create_dir(&parent).expect("parent");
        std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o000))
            .expect("deny traversal");
        let data_dir = parent.join("data");
        let keyless = AppContext::open_secret_store(&data_dir).err();
        let keyed = AppContext::open_secret_store_with_passphrase(
            &data_dir,
            SecretString::new(hex::encode(crate::test_support::keys::secret_bytes())),
        )
        .err();
        std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o700)).expect("restore");
        for error in [keyless, keyed] {
            let error = error.expect("denied data folder");
            assert!(
                matches!(error, TaskError::DataFolderAccessDenied { .. }),
                "{error:?}"
            );
            assert!(
                error.to_string().contains("permission to change"),
                "{error}"
            );
        }
    }

    #[test]
    fn vault_contention_and_wrong_passphrase_keep_their_handling() {
        use platform_wallet_storage::secrets::{SecretStoreError, SecretString};
        let dir = tempfile::tempdir().expect("tempdir");
        let passphrase = hex::encode(crate::test_support::keys::secret_bytes());
        let store = AppContext::open_secret_store_with_passphrase(
            dir.path(),
            SecretString::new(passphrase),
        )
        .expect("create protected vault");
        let held = AppContext::open_secret_store(dir.path()).expect_err("held vault");
        assert!(
            matches!(&held, TaskError::SecretStore { source }
            if matches!(source.as_ref(), SecretStoreError::AlreadyLocked)),
            "{held:?}"
        );
        assert!(held.to_string().contains("no other copy"), "{held}");
        drop(store);
        let wrong = AppContext::open_secret_store(dir.path()).expect_err("protected vault");
        assert!(wrong.is_secret_store_wrong_passphrase(), "{wrong:?}");
        assert!(wrong.is_recoverable_secret_store_passphrase_error());
    }

    #[cfg(unix)]
    #[test]
    fn vault_under_a_sticky_shared_parent_can_open() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700))
            .expect("secure ancestor");
        let shared = dir.path().join("shared");
        std::fs::create_dir(&shared).expect("shared parent");
        std::fs::set_permissions(&shared, std::fs::Permissions::from_mode(0o1777)).expect("sticky");
        AppContext::open_secret_store(&shared.join("data")).expect("sticky parent is allowed");
    }

    /// `AppContext::new`'s error for `network` over a data folder whose
    /// `.env` holds `env`.
    fn app_context_error(env: &str, network: Network) -> NetworkContextError {
        use crate::database::test_helpers::create_database_at_path;

        assert!(crate::test_support::is_test_child(), "isolate .env loading");

        let temp_dir = tempfile::tempdir().expect("tempdir");
        let data_dir = temp_dir.path().to_path_buf();
        std::fs::write(data_dir.join(".env"), env).expect("write .env");
        let db = Arc::new(create_database_at_path(&data_dir.join("data.db")).expect("db"));
        let app_kv = AppContext::open_app_kv(&data_dir).expect("app kv");
        let secret_store = AppContext::open_secret_store(&data_dir).expect("secret store");

        let result = AppContext::new(
            data_dir,
            network,
            db,
            Arc::new(TaskManager::new()),
            Arc::new(ConnectionStatus::new()),
            egui::Context::default(),
            app_kv,
            secret_store,
            crate::model::user_role::UserRoleCell::default(),
        );
        let Err(error) = result else {
            panic!("the settings must be refused");
        };
        error
    }

    /// A network whose saved node addresses cannot be parsed reports that
    /// reason instead of an unexplained failure.
    #[test]
    fn app_context_reports_invalid_node_addresses() {
        // Loading the .env sets process variables, so run in a child process.
        if crate::test_support::run_test_in_child(
            "context::tests::app_context_reports_invalid_node_addresses",
            &[],
        ) {
            return;
        }
        let error = app_context_error(
            "TESTNET_dapi_addresses=http://[bad\nTESTNET_core_host=127.0.0.1\n",
            Network::Testnet,
        );
        assert!(
            matches!(
                error,
                NetworkContextError::InvalidDapiAddresses {
                    network: Network::Testnet,
                    ..
                }
            ),
            "{error:?}"
        );
    }

    /// A network whose saved setting has an unusable value is reported as
    /// invalid, not as missing.
    #[test]
    fn app_context_reports_invalid_network_settings() {
        if crate::test_support::run_test_in_child(
            "context::tests::app_context_reports_invalid_network_settings",
            &[],
        ) {
            return;
        }
        let error = app_context_error(
            "MAINNET_core_host=127.0.0.1\nTESTNET_core_rpc_port=invalid\n",
            Network::Testnet,
        );
        assert!(
            matches!(
                error,
                NetworkContextError::InvalidSettings {
                    network: Network::Testnet,
                    ..
                }
            ),
            "{error:?}"
        );
    }

    #[test]
    fn app_context_reports_invalid_settings_when_no_network_is_valid() {
        if crate::test_support::run_test_in_child(
            "context::tests::app_context_reports_invalid_settings_when_no_network_is_valid",
            &[],
        ) {
            return;
        }
        let error = app_context_error("TESTNET_core_rpc_port=invalid\n", Network::Testnet);
        assert!(
            matches!(
                error,
                NetworkContextError::InvalidSettings {
                    network: Network::Testnet,
                    ..
                }
            ),
            "{error:?}"
        );
    }

    #[test]
    fn app_context_keeps_missing_settings_distinct() {
        if crate::test_support::run_test_in_child(
            "context::tests::app_context_keeps_missing_settings_distinct",
            &[],
        ) {
            return;
        }
        let error = app_context_error("MAINNET_core_host=127.0.0.1\n", Network::Testnet);
        assert!(
            matches!(
                error,
                NetworkContextError::NotConfigured {
                    network: Network::Testnet
                }
            ),
            "{error:?}"
        );
    }

    /// Regression: a connection rebuild gave the app a new SDK while the
    /// wallet backend kept the one it was built with, so wallet operations
    /// kept sending to the old DAPI addresses. The new SDK is built over the
    /// old SDK's address list, moved in place, so the new addresses, and any
    /// ban, reach the wallet backend too.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_rebuilt_connection_moves_the_wallet_backend_to_the_new_addresses() {
        use dash_sdk::dapi_client::Address;
        use std::collections::HashSet;

        let dir = tempfile::tempdir().expect("tempdir");
        let ctx = crate::context::test_support::wired_test_app_context(dir.path()).await;
        let new_addresses = ["https://10.0.0.1:443", "https://10.0.0.2:443"];
        ctx.config.write().expect("config").dapi_addresses = Some(new_addresses.join(","));

        Arc::clone(&ctx)
            .reinit_core_client_and_sdk()
            .expect("rebuild");

        let addresses_of = |list: &AddressList| -> HashSet<String> {
            list.ban_info().into_iter().map(|info| info.uri).collect()
        };
        let expected: HashSet<String> = new_addresses
            .iter()
            .map(|uri| uri.parse::<Address>().expect("address").to_string())
            .collect();
        let backend = ctx.wallet_backend().expect("wired backend");
        assert_eq!(addresses_of(backend.sdk().address_list()), expected);
        assert_eq!(addresses_of(ctx.sdk.load().address_list()), expected);

        let banned: Address = new_addresses[0].parse().expect("address");
        assert!(backend.sdk().address_list().ban(&banned));
        assert!(
            ctx.sdk.load().address_list().is_banned(&banned),
            "the app's SDK and the wallet's SDK share one list"
        );
    }

    /// A rebuild that fails leaves every SDK on the old addresses: the shared
    /// list must not move to the new addresses unless the whole rebuild is
    /// applied, or the wallet backend would talk to endpoints the app's
    /// connection settings were never switched to.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_failed_rebuild_leaves_the_shared_addresses_untouched() {
        use std::collections::HashSet;

        let dir = tempfile::tempdir().expect("tempdir");
        let ctx = crate::context::test_support::wired_test_app_context(dir.path()).await;
        let addresses_of = |list: &AddressList| -> HashSet<String> {
            list.ban_info().into_iter().map(|info| info.uri).collect()
        };
        let sdk_before = ctx.sdk.load_full();
        let before = addresses_of(sdk_before.address_list());
        assert!(!before.is_empty(), "the fixture starts with addresses");
        assert!(!before.iter().any(|uri| uri.contains("10.0.0.7")));
        ctx.config.write().expect("config").dapi_addresses =
            Some("https://10.0.0.7:443".to_string());

        // Fail the rebuild: a poisoned provider lock makes its read fail.
        let poisoner = Arc::clone(&ctx);
        std::thread::spawn(move || {
            let _guard = poisoner.spv_context_provider.write().expect("provider");
            panic!("poison the provider lock");
        })
        .join()
        .expect_err("the poisoning thread panics");

        let result = Arc::clone(&ctx).reinit_core_client_and_sdk();

        assert!(result.is_err(), "the rebuild must fail");
        assert!(
            Arc::ptr_eq(&sdk_before, &ctx.sdk.load_full()),
            "the old SDK stays in place"
        );
        let backend = ctx.wallet_backend().expect("wired backend");
        assert_eq!(addresses_of(backend.sdk().address_list()), before);
        assert_eq!(addresses_of(ctx.sdk.load().address_list()), before);
    }

    /// Without a wallet backend, a rebuild still moves the app to the new
    /// addresses.
    #[test]
    fn a_rebuilt_connection_without_a_wallet_backend_uses_the_new_addresses() {
        let dir = tempfile::tempdir().expect("tempdir");
        let ctx = crate::context::test_support::test_app_context(dir.path());
        ctx.config.write().expect("config").dapi_addresses =
            Some("https://10.0.0.9:443".to_string());

        Arc::clone(&ctx)
            .reinit_core_client_and_sdk()
            .expect("rebuild");

        let sdk = ctx.sdk.load();
        let uris: Vec<String> = sdk
            .address_list()
            .ban_info()
            .into_iter()
            .map(|info| info.uri)
            .collect();
        assert_eq!(uris.len(), 1);
        assert!(uris[0].contains("10.0.0.9"), "{uris:?}");
    }

    /// Every network starts at DET's minimum, without claiming it was verified.
    #[test]
    fn minimum_protocol_14_seeds_every_network() {
        use crate::context::test_support::test_app_context_for_network;
        for network in [
            Network::Mainnet,
            Network::Testnet,
            Network::Devnet,
            Network::Regtest,
        ] {
            let tmp = tempfile::tempdir().expect("tempdir");
            let ctx = test_app_context_for_network(tmp.path(), network);
            assert_eq!(ctx.platform_version().protocol_version, 14, "{network:?}");
            assert_eq!(ctx.protocol_version_info().verified_version, None);
        }
    }

    /// Once the SDK runs at protocol 15, the context builds with 15 and serves
    /// the system contracts protocol 15 defines — not the ones loaded at boot.
    #[test]
    fn platform_version_and_system_contracts_follow_the_sdk() {
        use crate::context::test_support::test_app_context_for_network;
        use dash_sdk::dpp::system_data_contracts::{SystemDataContract, load_system_data_contract};

        let tmp = tempfile::tempdir().expect("tempdir");
        let ctx = test_app_context_for_network(tmp.path(), Network::Mainnet);
        let v15 = PlatformVersion::get(15).expect("protocol 15");
        let boot_dashpay = ctx.dashpay_contract();
        assert_eq!(
            *boot_dashpay,
            load_system_data_contract(
                SystemDataContract::Dashpay,
                crate::sdk_wrapper::MIN_PLATFORM_VERSION
            )
            .unwrap(),
            "boot uses DET minimum"
        );

        crate::context::test_support::set_sdk_protocol_version(&ctx, 15);

        assert_eq!(ctx.platform_version().protocol_version, 15);
        for (served, contract) in [
            (ctx.dashpay_contract(), SystemDataContract::Dashpay),
            (ctx.withdraws_contract(), SystemDataContract::Withdrawals),
            (
                ctx.token_history_contract(),
                SystemDataContract::TokenHistory,
            ),
            (ctx.dpns_contract(), SystemDataContract::DPNS),
            (
                ctx.keyword_search_contract(),
                SystemDataContract::KeywordSearch,
            ),
        ] {
            assert_eq!(*served, load_system_data_contract(contract, v15).unwrap());
        }
        assert_eq!(ctx.dashpay_contract().id(), boot_dashpay.id());
    }

    /// The proven protocol version is the current SDK's verified one: none at
    /// boot, the proven number once a verified response carried it, and none
    /// again on a rebuilt connection, whose SDK has verified nothing.
    #[test]
    fn the_proven_protocol_version_follows_the_current_sdk() {
        use crate::context::test_support::{prove_protocol_version, test_app_context};
        let temp_dir = tempfile::tempdir().expect("tempdir");
        let ctx = test_app_context(temp_dir.path());
        assert_eq!(ctx.protocol_version_info().verified_version, None, "boot");

        prove_protocol_version(&ctx, 14);
        let info = ctx.protocol_version_info();
        assert_eq!(info.verified_version, Some(14));
        assert!(!info.newer_protocol_available);

        ctx.sdk.store(Arc::new(dash_sdk::Sdk::new_mock()));
        assert_eq!(
            ctx.protocol_version_info().verified_version,
            None,
            "rebuilt connection"
        );
    }

    /// A proven version this build does not define is reported as proven and
    /// flagged as newer than this build: nothing here knows its rules.
    #[test]
    fn an_unknown_proven_version_is_flagged_as_newer() {
        use crate::context::test_support::{prove_protocol_version, test_app_context};
        use dash_sdk::dpp::version::LATEST_VERSION;
        let temp_dir = tempfile::tempdir().expect("tempdir");
        let ctx = test_app_context(temp_dir.path());

        prove_protocol_version(&ctx, LATEST_VERSION + 1);

        let info = ctx.protocol_version_info();
        assert_eq!(info.verified_version, Some(LATEST_VERSION + 1));
        assert_eq!(info.maximum_supported_version, LATEST_VERSION);
        assert!(info.newer_protocol_available);
    }

    /// Contest windows stay consistent as the SDK ratchets upward from DET's
    /// minimum (`MIN_PLATFORM_VERSION`) to a newer supported protocol.
    #[test]
    fn contest_durations_match_the_minimum_for_every_supported_version() {
        use crate::model::dpns::contest_durations;

        let newest = PlatformVersion::latest().protocol_version;
        for network in [Network::Mainnet, Network::Testnet] {
            let minimum = crate::sdk_wrapper::MIN_PLATFORM_VERSION.protocol_version;
            let pinned = contest_durations(
                network,
                PlatformVersion::get(minimum).expect("minimum supported version"),
            );
            for protocol_version in minimum..=newest {
                let live = PlatformVersion::get(protocol_version).expect("known version");
                assert_eq!(
                    contest_durations(network, live),
                    pinned,
                    "protocol {protocol_version} on {network}"
                );
            }
        }
    }

    #[test]
    fn install_secret_prompt_recovers_poisoned_slot() {
        use crate::context::test_support::test_app_context;
        use crate::wallet_backend::secret_prompt::test_support::TestPrompt;

        let tmp = tempfile::tempdir().expect("tempdir");
        let ctx = test_app_context(tmp.path());
        let poisoned = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = ctx.secret_prompt.0.lock().expect("prompt slot lock");
            panic!("poison prompt slot");
        }));
        assert!(poisoned.is_err(), "the prompt slot must be poisoned");

        let prompt: Arc<dyn SecretPrompt> = Arc::new(TestPrompt::never());
        ctx.install_secret_prompt(Arc::clone(&prompt));
        assert!(
            Arc::ptr_eq(&prompt, &ctx.secret_prompt()),
            "install_secret_prompt must replace the host after lock poisoning"
        );
    }

    #[test]
    fn wallet_name_with_spaces_is_url_encoded() {
        let base = "http://127.0.0.1:9998";
        let name = "my test wallet";
        let encoded = urlencoding::encode(name);
        let url = format!("{}/wallet/{}", base, encoded);
        assert_eq!(url, "http://127.0.0.1:9998/wallet/my%20test%20wallet");
        assert!(!url.contains(' '));
    }

    // ── FR-6 resolution-layer boundary (B1) ──────────────────────────────────

    /// Build an offline, wired `AppContext` (no network I/O) so the identity
    /// store is a real, writable DB the accessors read from. Returns the temp
    /// dir (kept alive by the caller) alongside the context.
    async fn offline_ctx() -> (tempfile::TempDir, std::sync::Arc<AppContext>) {
        use crate::app_dir::ensure_env_file;
        use crate::backend_task::TaskResult;
        use crate::context::connection_status::ConnectionStatus;
        use crate::database::test_helpers::create_database_at_path;
        use crate::utils::egui_mpsc::SenderAsync;
        use crate::utils::tasks::TaskManager;

        let temp_dir = tempfile::tempdir().expect("tempdir");
        let data_dir = temp_dir.path().to_path_buf();
        ensure_env_file(&data_dir).expect("write .env");
        let db =
            std::sync::Arc::new(create_database_at_path(&data_dir.join("data.db")).expect("db"));
        let app_kv = AppContext::open_app_kv(&data_dir).expect("app kv");
        let secret_store = AppContext::open_secret_store(&data_dir).expect("secret store");
        let ctx = AppContext::new(
            data_dir,
            dash_sdk::dpp::dashcore::Network::Testnet,
            db,
            std::sync::Arc::new(TaskManager::new()),
            std::sync::Arc::new(ConnectionStatus::new()),
            egui::Context::default(),
            app_kv,
            secret_store,
            crate::model::user_role::UserRoleCell::default(),
        )
        .expect("offline testnet AppContext::new");
        let (tx, _rx) = tokio::sync::mpsc::channel::<TaskResult>(32);
        let sender = SenderAsync::new(tx, ctx.egui_ctx().clone());
        ctx.ensure_wallet_backend(sender)
            .await
            .expect("wire wallet backend offline");
        (temp_dir, ctx)
    }

    /// A context with no frame loop installed, as in a headless process,
    /// sinks every report it is handed through one sender for its life, and
    /// the sink ends with the task manager's shutdown.
    #[tokio::test]
    async fn a_headless_context_sinks_frame_loop_reports_until_shutdown() {
        use crate::utils::tasks::TaskShutdownOutcome;
        let temp_dir = tempfile::tempdir().expect("tempdir");
        let ctx = crate::context::test_support::test_app_context(temp_dir.path());
        let sender = ctx.frame_loop_sender();
        for _ in 0..100 {
            sender
                .send(TaskResult::Repaint)
                .await
                .expect("the sink reads reports past the channel's capacity");
        }
        ctx.frame_loop_sender()
            .send(TaskResult::Repaint)
            .await
            .expect("later callers share the sink");
        assert_eq!(
            ctx.subtasks
                .shutdown_async()
                .await
                .expect("shutdown outcome"),
            TaskShutdownOutcome::Complete,
            "the sink ends on shutdown although the context still holds its sender"
        );
    }

    /// An installed frame loop is what every later caller gets.
    #[tokio::test]
    async fn an_installed_frame_loop_takes_every_report() {
        let temp_dir = tempfile::tempdir().expect("tempdir");
        let ctx = crate::context::test_support::test_app_context(temp_dir.path());
        let (tx, mut rx) = tokio::sync::mpsc::channel(4);
        ctx.install_frame_loop(SenderAsync::new(tx, ctx.egui_ctx().clone()));
        ctx.frame_loop_sender()
            .send(TaskResult::Repaint)
            .await
            .expect("send to the installed frame loop");
        assert!(matches!(rx.try_recv(), Ok(TaskResult::Repaint)));
    }

    /// Regression (mn-live-qa Bug 1): the user role is a single app-global value
    /// shared by every per-network `AppContext`. Setting it on the context for
    /// one network must be observable from the context for another — otherwise
    /// the left-nav feature gate (`FeatureGate::Masternodes`) reads a stale value
    /// on whichever per-network context the app renders from, and the
    /// Power-gated Masternodes tab never appears until an app restart re-reads
    /// the persisted role.
    #[test]
    fn user_role_is_shared_across_network_contexts() {
        use crate::app_dir::ensure_env_file;
        use crate::context::connection_status::ConnectionStatus;
        use crate::database::test_helpers::create_database_at_path;
        use crate::utils::tasks::TaskManager;
        use dash_sdk::dpp::dashcore::Network;

        let temp_dir = tempfile::tempdir().expect("tempdir");
        let data_dir = temp_dir.path().to_path_buf();
        ensure_env_file(&data_dir).expect("write .env");
        let db =
            std::sync::Arc::new(create_database_at_path(&data_dir.join("data.db")).expect("db"));
        let app_kv = AppContext::open_app_kv(&data_dir).expect("app kv");
        let secret_store = AppContext::open_secret_store(&data_dir).expect("secret store");
        let subtasks = std::sync::Arc::new(TaskManager::new());
        let connection_status = std::sync::Arc::new(ConnectionStatus::new());
        let egui_ctx = egui::Context::default();
        // A single app-global role cell, owned by `AppState` and shared into
        // every per-network context (mirrors the real construction path).
        let user_role = UserRoleCell::new(UserRole::Everyday);

        // The startup context (Mainnet) and a second context (Testnet) built the
        // way `AppState` builds one on a live network switch — reusing the shared
        // db / kv / secret store / role cell.
        let mainnet = AppContext::new(
            data_dir.clone(),
            Network::Mainnet,
            db.clone(),
            subtasks.clone(),
            connection_status.clone(),
            egui_ctx.clone(),
            app_kv.clone(),
            secret_store.clone(),
            user_role.clone(),
        )
        .expect("mainnet AppContext::new");
        let testnet = AppContext::new(
            data_dir,
            Network::Testnet,
            db,
            subtasks,
            connection_status,
            egui_ctx,
            app_kv,
            secret_store,
            user_role,
        )
        .expect("testnet AppContext::new");

        assert_eq!(mainnet.user_role(), UserRole::Everyday);
        assert_eq!(testnet.user_role(), UserRole::Everyday);

        // Raise the role on ONE context, exactly as the Settings selector does.
        mainnet.set_user_role(UserRole::Power);

        assert_eq!(
            testnet.user_role(),
            UserRole::Power,
            "a role set on one network's context must be visible on another \
             network's context"
        );
    }

    /// Animation gating is derived from the shared role, so it cannot go stale on
    /// a context the role change did not pass through.
    ///
    /// The role cell is app-global, but an `AppContext` exists per network. A
    /// mirrored `animate` flag was only refreshed on the context `set_user_role`
    /// was called on, leaving an idle sibling (testnet, while mainnet is active)
    /// to animate — or not — according to a role the user had already left behind,
    /// until the next role change happened to land on it.
    #[test]
    fn animation_gating_follows_the_role_on_every_network_context() {
        use crate::app_dir::ensure_env_file;
        use crate::context::connection_status::ConnectionStatus;
        use crate::database::test_helpers::create_database_at_path;
        use crate::utils::tasks::TaskManager;
        use dash_sdk::dpp::dashcore::Network;

        let temp_dir = tempfile::tempdir().expect("tempdir");
        let data_dir = temp_dir.path().to_path_buf();
        ensure_env_file(&data_dir).expect("write .env");
        let db =
            std::sync::Arc::new(create_database_at_path(&data_dir.join("data.db")).expect("db"));
        let app_kv = AppContext::open_app_kv(&data_dir).expect("app kv");
        let secret_store = AppContext::open_secret_store(&data_dir).expect("secret store");
        let subtasks = std::sync::Arc::new(TaskManager::new());
        let connection_status = std::sync::Arc::new(ConnectionStatus::new());
        let egui_ctx = egui::Context::default();
        let user_role = UserRoleCell::new(UserRole::Everyday);

        let mainnet = AppContext::new(
            data_dir.clone(),
            Network::Mainnet,
            db.clone(),
            subtasks.clone(),
            connection_status.clone(),
            egui_ctx.clone(),
            app_kv.clone(),
            secret_store.clone(),
            user_role.clone(),
        )
        .expect("mainnet AppContext::new");
        let testnet = AppContext::new(
            data_dir,
            Network::Testnet,
            db,
            subtasks,
            connection_status,
            egui_ctx,
            app_kv,
            secret_store,
            user_role,
        )
        .expect("testnet AppContext::new");

        assert!(
            mainnet.animations_enabled() && testnet.animations_enabled(),
            "Everyday keeps the animated UI on every context"
        );

        // The role is raised on the ACTIVE context only — the idle sibling never
        // sees the call, exactly as on a live role switch.
        mainnet.set_user_role(UserRole::Power);

        assert!(
            !mainnet.animations_enabled(),
            "Power stills the UI: animation clutters an operator workflow"
        );
        assert!(
            !testnet.animations_enabled(),
            "an idle network's context must observe the role change too, not keep \
             animating from the role the user left behind"
        );

        // …and back down, so the derivation tracks in both directions.
        testnet.set_user_role(UserRole::Everyday);
        assert!(mainnet.animations_enabled() && testnet.animations_enabled());
    }

    /// The test-only override wins over the role: `AppState::with_animations(false)`
    /// keeps the frame loop still for an automated run whatever role the fixture
    /// happens to hold, and a later role change must not silently re-enable it.
    #[test]
    fn disabling_animations_survives_a_role_change() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = crate::context::test_support::test_app_context(tmp.path());

        ctx.set_animations_disabled(true);
        assert!(!ctx.animations_enabled());

        ctx.set_user_role(UserRole::Everyday);
        assert!(
            !ctx.animations_enabled(),
            "an explicit override must not be undone by a role change"
        );
    }

    /// The signing override in `state_transition_options` is gated strictly at
    /// the Developer role: only `Developer` relaxes the security-level and
    /// purpose signing checks. Everyday and Power must receive `None`.
    #[test]
    fn state_transition_options_signing_override_is_developer_only() {
        use crate::app_dir::ensure_env_file;
        use crate::context::connection_status::ConnectionStatus;
        use crate::database::test_helpers::create_database_at_path;
        use crate::utils::tasks::TaskManager;
        use dash_sdk::dpp::dashcore::Network;

        let temp_dir = tempfile::tempdir().expect("tempdir");
        let data_dir = temp_dir.path().to_path_buf();
        ensure_env_file(&data_dir).expect("write .env");
        let db =
            std::sync::Arc::new(create_database_at_path(&data_dir.join("data.db")).expect("db"));
        let app_kv = AppContext::open_app_kv(&data_dir).expect("app kv");
        let secret_store = AppContext::open_secret_store(&data_dir).expect("secret store");
        let ctx = AppContext::new(
            data_dir,
            Network::Testnet,
            db,
            std::sync::Arc::new(TaskManager::new()),
            std::sync::Arc::new(ConnectionStatus::new()),
            egui::Context::default(),
            app_kv,
            secret_store,
            UserRoleCell::new(UserRole::Everyday),
        )
        .expect("testnet AppContext::new");

        // Below Developer: no signing override.
        for role in [UserRole::Everyday, UserRole::Power] {
            ctx.set_user_role(role);
            assert!(
                ctx.state_transition_options().is_none(),
                "{role:?} must not receive the signing override"
            );
        }

        // Developer: override present with both relaxations enabled.
        ctx.set_user_role(UserRole::Developer);
        let opts = ctx
            .state_transition_options()
            .expect("Developer role must receive the signing override");
        assert!(opts.signing_options.allow_signing_with_any_security_level);
        assert!(opts.signing_options.allow_signing_with_any_purpose);
    }

    /// Seed one wallet-less identity of `identity_type` into the live identity
    /// DB and return its id.
    fn seed_typed(ctx: &AppContext, byte: u8, identity_type: IdentityType) -> Identifier {
        use crate::model::qualified_identity::IdentityStatus;
        use crate::model::qualified_identity::encrypted_key_storage::KeyStorage;
        use dash_sdk::dpp::identity::Identity;
        use dash_sdk::dpp::identity::accessors::IdentityGettersV0;
        use dash_sdk::dpp::version::PlatformVersion;

        let pv = PlatformVersion::latest();
        let identity = Identity::create_basic_identity(Identifier::from([byte; 32]), pv)
            .expect("basic identity");
        let id = identity.id();
        let qi = QualifiedIdentity {
            identity,
            associated_voter_identity: None,
            associated_operator_identity: None,
            associated_owner_key_id: None,
            identity_type,
            alias: Some(format!("seed-{byte:02x}")),
            private_keys: KeyStorage::default(),
            dpns_names: vec![],
            associated_wallets: std::collections::BTreeMap::new(),
            secret_access: None,
            wallet_index: None,
            top_ups: std::collections::BTreeMap::new(),
            status: IdentityStatus::PendingCreation,
            network: ctx.network(),
        };
        ctx.insert_local_qualified_identity(&qi, &None)
            .expect("seed identity insert");
        id
    }

    /// TC-FR6-01…06 + TC-NAV-12b — the User-only / masternode accessors split by
    /// type, and `resolve_selected_identity()` never resolves a masternode: not
    /// via keep-if-loaded, and not via the first-loaded fallback even when a
    /// masternode is the only/first loaded identity.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn fr6_accessors_and_resolution_filter_exclude_masternodes() {
        let (_dir, ctx) = offline_ctx().await;

        // TC-NAV-12b: only a masternode loaded, nothing selected → resolve is
        // None, never the masternode via the first-loaded fallback.
        let mn = seed_typed(&ctx, 0x91, IdentityType::Masternode);
        assert_eq!(ctx.selected_identity_id(), None, "nothing selected");
        assert!(
            ctx.resolve_selected_identity().is_none(),
            "a lone masternode must never resolve as the app-global identity"
        );
        assert_eq!(
            ctx.load_local_masternode_identities().unwrap().len(),
            1,
            "the masternode accessor lists the masternode"
        );
        assert!(
            ctx.load_local_user_identities().unwrap().is_empty(),
            "the User accessor excludes the masternode"
        );

        // Add an Evonode and a User.
        let evo = seed_typed(&ctx, 0xE2, IdentityType::Evonode);
        let user = seed_typed(&ctx, 0x71, IdentityType::User);

        let user_ids: Vec<Identifier> = ctx
            .load_local_user_identities()
            .unwrap()
            .iter()
            .map(|qi| qi.identity.id())
            .collect();
        assert_eq!(user_ids, vec![user], "User accessor lists only the User id");

        let mn_ids: std::collections::BTreeSet<Identifier> = ctx
            .load_local_masternode_identities()
            .unwrap()
            .iter()
            .map(|qi| qi.identity.id())
            .collect();
        assert_eq!(
            mn_ids,
            [mn, evo].into_iter().collect(),
            "masternode accessor lists MN + Evonode, never the User"
        );

        // The control: the unfiltered accessor still lists all three (the legacy
        // Identities table reads this — masternodes stay visible there).
        assert_eq!(
            ctx.load_local_qualified_identities().unwrap().len(),
            3,
            "the unfiltered accessor keeps MN/Evonode (legacy table control)"
        );

        // With a User present, resolve falls back to the User, never the MN/Evo.
        assert_eq!(
            ctx.resolve_selected_identity().map(|qi| qi.identity.id()),
            Some(user),
            "resolve falls back to the first User, never a masternode",
        );
    }

    /// TC-NAV-12c — a masternode persisted as `selected_identity_id` in a prior
    /// session is sanitized to `None` on context load; a User selection is kept.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn fr6_stale_masternode_selection_sanitized_on_restore() {
        let (_dir, ctx) = offline_ctx().await;
        let mn = seed_typed(&ctx, 0xA1, IdentityType::Masternode);
        let user = seed_typed(&ctx, 0x72, IdentityType::User);

        // Persist a masternode as the selection (the pre-FR-6 Hub allowed this).
        ctx.set_selected_identity(Some(mn));
        assert_eq!(ctx.selected_identity_id(), Some(mn), "MN persisted");

        // Even before restore, the resolution filter refuses to resolve the MN.
        assert_eq!(
            ctx.resolve_selected_identity().map(|qi| qi.identity.id()),
            Some(user),
            "resolution filter alone never resolves the persisted masternode",
        );

        // Context-load sanitization clears the stale MN selection in memory.
        ctx.restore_selected_identity_from_kv();
        assert_eq!(
            ctx.selected_identity_id(),
            None,
            "a stale masternode selection is cleared on load",
        );

        // A User selection survives the same sanitization.
        ctx.set_selected_identity(Some(user));
        ctx.restore_selected_identity_from_kv();
        assert_eq!(
            ctx.selected_identity_id(),
            Some(user),
            "a User selection is kept by the sanitizer",
        );
    }

    async fn observe_dispatch(
        coordinator: Arc<DpnsVoteDispatchCoordinator>,
        voter_id: Identifier,
        active: Arc<std::sync::atomic::AtomicUsize>,
        maximum: Arc<std::sync::atomic::AtomicUsize>,
    ) {
        let _guard = coordinator.acquire(voter_id).await.unwrap();
        let now = active.fetch_add(1, Ordering::SeqCst) + 1;
        maximum.fetch_max(now, Ordering::SeqCst);
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        active.fetch_sub(1, Ordering::SeqCst);
    }

    #[tokio::test]
    async fn dpns_dispatch_serializes_independent_operations_for_one_voter() {
        let coordinator = Arc::new(DpnsVoteDispatchCoordinator::default());
        let active = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let maximum = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let voter = Identifier::from([7; 32]);
        let first = tokio::spawn(observe_dispatch(
            Arc::clone(&coordinator),
            voter,
            Arc::clone(&active),
            Arc::clone(&maximum),
        ));
        let second = tokio::spawn(observe_dispatch(
            coordinator,
            voter,
            Arc::clone(&active),
            Arc::clone(&maximum),
        ));
        first.await.unwrap();
        second.await.unwrap();

        assert_eq!(maximum.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn dpns_dispatch_bounds_independent_voters() {
        let coordinator = Arc::new(DpnsVoteDispatchCoordinator::default());
        let active = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let maximum = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let tasks = (0..8)
            .map(|voter| {
                tokio::spawn(observe_dispatch(
                    Arc::clone(&coordinator),
                    Identifier::from([voter; 32]),
                    Arc::clone(&active),
                    Arc::clone(&maximum),
                ))
            })
            .collect::<Vec<_>>();
        for task in tasks {
            task.await.unwrap();
        }

        assert_eq!(maximum.load(Ordering::SeqCst), MAX_CONCURRENT_DPNS_VOTERS);
    }

    /// Regression: the owner of an identity stored without a wallet link was
    /// read from its DPNS signing key, so an identity whose keys are all bound
    /// to another contract had no owner.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_unlinked_identity_is_owned_by_the_wallet_deriving_its_keys() {
        use dash_sdk::dpp::identity::identity_public_key::contract_bounds::ContractBounds;
        let dir = tempfile::tempdir().expect("tempdir");
        let ctx = crate::context::test_support::wired_test_app_context(dir.path()).await;
        let (identity, wallet) = crate::context::test_support::identity_with_bound_wallet_key(
            ContractBounds::SingleContract {
                id: ctx.dashpay_contract().id(),
            },
        );
        let seed_hash = wallet.read().expect("wallet").seed_hash();
        ctx.wallet_context().insert_test_wallet(seed_hash, wallet);
        ctx.insert_local_qualified_identity(&identity, &None)
            .expect("store identity");

        assert_eq!(
            ctx.owning_wallet_hash(identity.identity.id()),
            Some(seed_hash)
        );
    }

    /// Regression: an unlinked identity whose keys come from two wallets was
    /// owned by the wallet of its lowest key id, no longer by the wallet of
    /// its DPNS signing key as before, so Add Identity could preselect the
    /// other wallet. The signing-key wallet comes first again.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_unlinked_identity_is_owned_by_its_signing_key_wallet_first() {
        use crate::context::test_support::{auth_key, hold_as_wallet_reference};
        use dash_sdk::dpp::identity::SecurityLevel;
        use dash_sdk::dpp::identity::accessors::IdentitySettersV0;
        use dash_sdk::dpp::identity::identity_public_key::contract_bounds::ContractBounds;
        let dir = tempfile::tempdir().expect("tempdir");
        let ctx = crate::context::test_support::wired_test_app_context(dir.path()).await;
        // Key 1, bound to DashPay, from wallet A; key 2, the DPNS signing
        // key, from wallet B.
        let (mut identity, wallet_a) = crate::context::test_support::identity_with_bound_wallet_key(
            ContractBounds::SingleContract {
                id: ctx.dashpay_contract().id(),
            },
        );
        let wallet_b =
            crate::model::wallet::test_support::open_wallet_on(crate::test_support::keys::seed());
        let hash_a = wallet_a.read().expect("wallet").seed_hash();
        let hash_b = wallet_b.seed_hash();
        assert_ne!(hash_a, hash_b);
        let mut keys = identity.identity.public_keys().clone();
        keys.insert(2, auth_key(2, SecurityLevel::HIGH));
        identity.identity.set_public_keys(keys);
        hold_as_wallet_reference(&mut identity, 2, hash_b);
        ctx.wallet_context().insert_test_wallet(hash_a, wallet_a);
        ctx.wallet_context()
            .insert_test_wallet(hash_b, Arc::new(std::sync::RwLock::new(wallet_b)));
        ctx.insert_local_qualified_identity(&identity, &None)
            .expect("store identity");

        assert_eq!(ctx.owning_wallet_hash(identity.identity.id()), Some(hash_b));
    }
}
