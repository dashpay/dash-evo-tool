use dash_sdk::dpp::data_contract::GroupContractPosition;
pub mod events;
use crate::backend_task::contested_names::ContestedResourceTask;
use crate::backend_task::contract::ContractTask;
use crate::backend_task::core::{CoreItem, CoreTask};
use crate::backend_task::dashpay::{ContactData, DashPayTask};
use crate::backend_task::document::DocumentTask;
use crate::backend_task::error::{DapiAddressAvailability, TaskError};
use crate::backend_task::identity::IdentityTask;
use crate::backend_task::platform_info::{PlatformInfoTaskRequestType, PlatformInfoTaskResult};
use crate::backend_task::system_task::SystemTask;
use crate::backend_task::wallet::WalletTask;
use crate::context::AppContext;
use crate::context::identity_load_registry::IdentityLoadToken;
use crate::model::dpns_voting::{
    DpnsScheduledVoteClearOutcome, DpnsScheduledVoteKey, DpnsVoteOperationId, DpnsVoteTargetKey,
};
use crate::model::grovestark_prover::ProofDataOutput;
use crate::model::masternode_input::decode_identity_id;
use crate::model::qualified_identity::QualifiedIdentity;
use crate::model::token_creator::registration::RegistrationStatus;
use crate::model::wallet::{PlatformAddressUpdates, WalletSeedHash};
use crate::ui::tokens::tokens_screen::{
    ContractDescriptionInfo, IdentityTokenIdentifier, TokenInfo,
};
use crate::utils::egui_mpsc::SenderAsync;
use crate::utils::tasks::TaskManager;
use contested_names::ScheduledDPNSVote;
use dash_sdk::dpp::address_funds::PlatformAddress;
use dash_sdk::dpp::balances::credits::TokenAmount;
use dash_sdk::dpp::dashcore::Network;
use dash_sdk::dpp::data_contract::associated_token::token_perpetual_distribution::distribution_function;
use dash_sdk::dpp::group::group_action::GroupAction;
use dash_sdk::dpp::identity::accessors::IdentityGettersV0;
use dash_sdk::dpp::key_wallet::bip32::DerivationPath;
use dash_sdk::dpp::prelude::DataContract;
use dash_sdk::dpp::state_transition::StateTransition;
use dash_sdk::dpp::tokens::token_pricing_schedule::TokenPricingSchedule;
use dash_sdk::platform::proto::get_documents_request::get_documents_request_v0::Start;
use dash_sdk::platform::{Document, DocumentQuery, Identifier};
use dash_sdk::query_types::{Documents, IndexMap};
pub use events::{CacheDomain, CacheUpdate, TaskResult};
pub(crate) use events::{as_request, in_current_request};
use futures::future::join_all;
use grovestark::GroveSTARKTask;
use migration::MigrationTask;
use shielded::ShieldedTask;
use std::collections::BTreeMap;
use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use tokens::TokenTask;

pub mod broadcast_state_transition;
pub mod contested_names;
pub mod contract;
pub mod contract_fee_pots;
pub mod core;
pub mod dapi_discovery;
pub mod dashpay;
pub mod document;
pub mod error;
pub mod grovestark;
pub mod identity;
pub mod migration;
pub mod platform_info;
pub mod register_contract;
pub mod shielded;
pub mod system_task;
pub mod tokens;
pub mod update_data_contract;
pub mod wallet;

pub(crate) const NETWORK_REQUEST_TIMEOUT: Duration = Duration::from_secs(90);
static BACKEND_TASK_DISPATCH_ID: AtomicU64 = AtomicU64::new(0);

pub(crate) async fn await_network_request_with_timeout<T>(
    timeout_duration: Duration,
    request: impl Future<Output = T>,
    timeout_error: impl FnOnce(tokio::time::error::Elapsed) -> TaskError,
) -> Result<T, TaskError> {
    tokio::time::timeout(timeout_duration, request)
        .await
        .map_err(timeout_error)
}

pub(crate) async fn await_managed_network_request_with_timeout<T>(
    task_manager: Arc<TaskManager>,
    reaper_name: &'static str,
    timeout_duration: Duration,
    request: impl Future<Output = T> + Send + 'static,
    timeout_error: impl FnOnce(tokio::time::error::Elapsed) -> TaskError,
) -> Result<T, TaskError>
where
    T: Send + 'static,
{
    let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
    let reply = Arc::new(std::sync::Mutex::new(Some(reply_tx)));
    let request_reply = Arc::clone(&reply);
    let join_reply = Arc::clone(&reply);
    let registration = task_manager.spawn_tracked_sync(
        reaper_name,
        async move {
            let result = request.await;
            if let Some(reply) = request_reply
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
                let _ = reply.send(Err(crate::backend_task::error::BackendTaskJoinError::from(
                    source,
                )));
            }
        },
    );
    if registration.is_err() {
        return Err(TaskError::TaskManagerShuttingDown);
    }
    drop(reply);

    match tokio::time::timeout(timeout_duration, reply_rx).await {
        Ok(Ok(Ok(result))) => Ok(result),
        Ok(Ok(Err(source))) => Err(TaskError::BackendTaskFailed { source }),
        Ok(Err(_)) => Err(TaskError::TaskManagerShuttingDown),
        Err(source) => Err(timeout_error(source)),
    }
}

fn contextualize_dapi_result(
    result: Result<BackendTaskSuccessResult, TaskError>,
    availability: impl FnOnce() -> DapiAddressAvailability,
) -> Result<BackendTaskSuccessResult, TaskError> {
    match result {
        Ok(value) if value.contains_dapi_reachability_failure() => {
            Ok(value.contextualize_dapi_availability(availability()))
        }
        Err(error) if error.contains_dapi_reachability_failure() => {
            Err(error.contextualize_dapi_availability(availability()))
        }
        other => other,
    }
}

fn contextualize_wallet_backend_dapi_result(
    result: Result<BackendTaskSuccessResult, TaskError>,
    backend: &crate::wallet_backend::WalletBackend,
) -> Result<BackendTaskSuccessResult, TaskError> {
    contextualize_dapi_result(result, || DapiAddressAvailability::from_sdk(backend.sdk()))
}

fn contextualize_dapi_task_result(
    result: TaskResult,
    availability: DapiAddressAvailability,
) -> TaskResult {
    match result {
        TaskResult::Success { context, result } if result.contains_dapi_reachability_failure() => {
            TaskResult::Success {
                context,
                result: Box::new((*result).contextualize_dapi_availability(availability)),
            }
        }
        TaskResult::Error { context, error } if error.contains_dapi_reachability_failure() => {
            TaskResult::Error {
                context,
                error: error.contextualize_dapi_availability(availability),
            }
        }
        other => other,
    }
}

/// Returns `true` for backend tasks that read or write the
/// `WalletBackend` (and therefore the upstream `SecretStore` / sidecar
/// k/v). These tasks must short-circuit with
/// [`TaskError::WalletStorageNotReady`] while the cold-start migration
/// (`FinishUnwire`) is still in progress so the user sees the "data is
/// still being updated" banner instead of a misleading SDK timeout.
///
/// The list mirrors the family check above the `match` in
/// `run_backend_task`: identity / DashPay / Core / wallet / shielded
/// all funnel through `WalletBackend`. The migration task itself is
/// explicitly excluded — that is the work in progress.
fn is_wallet_touching(task: &BackendTask) -> bool {
    matches!(
        task,
        BackendTask::WalletTask(_)
            | BackendTask::CoreTask(_)
            | BackendTask::IdentityTask(_)
            | BackendTask::DashPayTask(_)
            | BackendTask::ShieldedTask(_)
            | BackendTask::MigrationTask(MigrationTask::RestoreFromPreviousVersion)
    )
}

/// The contact-request ID a wallet-touching `DashPayTask` acts on, if it is one
/// of the three paid contact actions the Identity Hub guards while in flight.
///
/// The migration gate uses this to reject such an action with
/// [`TaskError::DashPayContactRequestActionFailed`] so the Hub releases only that
/// request's in-flight guard; every other task names no request and keeps the
/// bare [`TaskError::WalletStorageNotReady`].
pub(crate) fn dashpay_request_id(task: &BackendTask) -> Option<Identifier> {
    let BackendTask::DashPayTask(task) = task else {
        return None;
    };
    match task.as_ref() {
        DashPayTask::AcceptContactRequest { request_id, .. }
        | DashPayTask::RejectContactRequest { request_id, .. }
        | DashPayTask::CancelContactRequest { request_id, .. } => Some(*request_id),
        _ => None,
    }
}

/// The owner and contact a direct contact details write acts on. The migration
/// gate names them in its refusal so the Identity Hub releases only that
/// write's guard.
fn dashpay_contact_info_target(task: &BackendTask) -> Option<(Identifier, Identifier)> {
    match task {
        BackendTask::DashPayTask(task) => match task.as_ref() {
            DashPayTask::UpdateContactInfo {
                identity,
                contact_id,
                ..
            } => Some((identity.identity.id(), *contact_id)),
            _ => None,
        },
        _ => None,
    }
}

/// The identity-load record `task` was dispatched under, when its caller marked
/// the load `Submitted` and is gating on it. `None` for every other task, and for
/// a load whose caller gates on nothing.
///
/// The id is parsed exactly as `load_identity` parses it, so the record named here
/// is the one that load would claim.
fn identity_load_ticket(task: &BackendTask) -> Option<(Identifier, IdentityLoadToken)> {
    let BackendTask::IdentityTask(IdentityTask::LoadIdentity(input)) = task else {
        return None;
    };
    let token = input.load_token?;
    let identity_id = decode_identity_id(&input.identity_id_input).ok()?;
    Some((identity_id, token))
}

/// Whether retrying in the app cannot fix a storage-open failure.
/// An in-use lineage check can be retried once the other connection finishes.
pub(crate) fn is_terminal_storage_open_error(error: &TaskError) -> bool {
    if matches!(error, TaskError::WalletDataCheckFailed { .. }) {
        return !error.is_wallet_data_check_in_use();
    }
    matches!(
        error,
        TaskError::WalletDataTooNew { .. }
            | TaskError::WalletDataIncompatible { .. }
            | TaskError::WalletStorageAccessDenied { .. }
            | TaskError::WalletStorageLockAccessDenied { .. }
            | TaskError::SecretStoreAccessDenied { .. }
            | TaskError::WalletDataNeedsUpgradeRelease { .. }
            | TaskError::AppDataNeedsUpgradeRelease { .. }
            | TaskError::WalletDataCheckCorrupt { .. }
            | TaskError::AppDataCheckCorrupt { .. }
            | TaskError::WalletDataJournalRecoveryFailed { .. }
    )
}

/// Information about fees for a platform state transition.
#[derive(Debug, Clone, PartialEq)]
pub struct FeeResult {
    /// The fee that was estimated before the operation.
    pub estimated_fee: u64,
    /// The actual fee paid, in credits. `None` when the operation only knows
    /// the estimate (the platform did not report a settled fee).
    pub actual_fee: Option<u64>,
}

impl FeeResult {
    /// Records both an estimate and the settled actual fee.
    pub fn new(estimated_fee: u64, actual_fee: u64) -> Self {
        Self {
            estimated_fee,
            actual_fee: Some(actual_fee),
        }
    }

    /// Records only the estimate; no actual fee is known.
    pub fn estimated_only(estimated_fee: u64) -> Self {
        Self {
            estimated_fee,
            actual_fee: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum BackendTask {
    IdentityTask(IdentityTask),
    DocumentTask(Box<DocumentTask>),
    ContractTask(Box<ContractTask>),
    ContestedResourceTask(ContestedResourceTask),
    CoreTask(CoreTask),
    DashPayTask(Box<DashPayTask>),
    BroadcastStateTransition(StateTransition),
    TokenTask(Box<TokenTask>),
    SystemTask(SystemTask),
    PlatformInfo(PlatformInfoTaskRequestType),
    GroveSTARKTask(GroveSTARKTask),
    WalletTask(WalletTask),
    ShieldedTask(ShieldedTask),
    /// Cold-start data-migration orchestrator. Drains legacy `data.db`
    /// rows into the upstream wallet storage; idempotent across launches.
    MigrationTask(MigrationTask),
    /// Rebuild the Core RPC client and SDK on the current network context.
    /// Dispatched when the user saves a new RPC password so the reinit
    /// (which includes DAPI discovery) runs off the UI thread.
    ReinitCoreClientAndSdk,
    /// Create a new network context and switch to it.
    /// Dispatched to `AppContext::run_backend_task`, which creates the new `AppContext`
    /// and optionally starts SPV sync when `start_spv` is true.
    SwitchNetwork {
        network: Network,
        start_spv: bool,
    },
    /// Discover DAPI nodes from the DCG-operated HTTPS service.
    DiscoverDapiNodes {
        network: Network,
    },
    None,
}

impl BackendTask {
    /// The identity whose credits pay for this task, for tasks whose handler
    /// does not store the payer's new balance itself.
    // TODO: interim. Remove `fee_payer` (and the balance read it drives) once
    // DET's paid operations run through platform-wallet `IdentityWallet`
    // methods, which persist the proven owner balance, and upstream syncs
    // identity credit balances periodically.
    // Known limit: two overlapping paid tasks for the same payer can store
    // the older read last; there is no ordering guard until that migration.
    pub(crate) fn fee_payer(&self) -> Option<Identifier> {
        use dash_sdk::dpp::data_contract::accessors::v0::DataContractV0Getters;
        let payer = match self {
            Self::TokenTask(task) => match task.as_ref() {
                TokenTask::SubmitTokenCreation { prepared } => {
                    return Some(prepared.contract.owner_id());
                }
                TokenTask::RegisterTokenContract { identity, .. }
                | TokenTask::PurchaseTokens { identity, .. }
                | TokenTask::SetDirectPurchasePrice { identity, .. } => identity,
                TokenTask::MintTokens {
                    sending_identity, ..
                }
                | TokenTask::TransferTokens {
                    sending_identity, ..
                } => sending_identity,
                TokenTask::BurnTokens { owner_identity, .. } => owner_identity,
                TokenTask::DestroyFrozenFunds { actor_identity, .. }
                | TokenTask::FreezeTokens { actor_identity, .. }
                | TokenTask::UnfreezeTokens { actor_identity, .. }
                | TokenTask::PauseTokens { actor_identity, .. }
                | TokenTask::ResumeTokens { actor_identity, .. }
                | TokenTask::ClaimTokens { actor_identity, .. } => actor_identity,
                TokenTask::UpdateTokenConfig {
                    identity_token_info,
                    ..
                } => &identity_token_info.identity,
                TokenTask::PrepareTokenCreation { .. }
                | TokenTask::CheckTokenCreation
                | TokenTask::SaveConfirmedTokenCreation { .. }
                | TokenTask::QueryMyTokenBalances
                | TokenTask::RefreshBalancesAfterOperation
                | TokenTask::TrackTokenBalancesAgain(_)
                | TokenTask::StopTrackingTokenBalance(_)
                | TokenTask::ClearOncePerIdentityClaimHint(_)
                | TokenTask::QueryDescriptionsByKeyword(..)
                | TokenTask::FetchTokenByContractId(_)
                | TokenTask::FetchTokenByTokenId(_)
                | TokenTask::SaveTokenLocally(_)
                | TokenTask::QueryTokenPricing(_)
                | TokenTask::EstimatePerpetualTokenRewardsWithExplanation { .. } => return None,
            },
            Self::ContractTask(task) => match task.as_ref() {
                ContractTask::RegisterDataContract(_, _, identity, _)
                | ContractTask::UpdateDataContract(_, identity, _) => identity,
                ContractTask::FetchContracts(_)
                | ContractTask::FetchContractsWithDescriptions(_)
                | ContractTask::FetchActiveGroupActions(..)
                | ContractTask::RemoveContract(_)
                | ContractTask::SaveDataContract(..) => return None,
                // Claims persist all paid balances from their proof themselves.
                ContractTask::FetchContractFeePots(_) | ContractTask::ClaimContractFees { .. } => {
                    return None;
                }
            },
            Self::DocumentTask(task) => match task.as_ref() {
                DocumentTask::BroadcastDocument {
                    qualified_identity, ..
                }
                | DocumentTask::DeleteIndexOnlyDocument {
                    qualified_identity, ..
                }
                | DocumentTask::DeleteDocument {
                    qualified_identity, ..
                }
                | DocumentTask::ReplaceDocument {
                    qualified_identity, ..
                }
                | DocumentTask::TransferDocument {
                    qualified_identity, ..
                }
                | DocumentTask::PurchaseDocument {
                    qualified_identity, ..
                }
                | DocumentTask::SetDocumentPrice {
                    qualified_identity, ..
                } => qualified_identity,
                DocumentTask::FetchDocuments(_) | DocumentTask::FetchDocumentsPage(_) => {
                    return None;
                }
            },
            Self::DashPayTask(task) => match task.as_ref() {
                DashPayTask::UpdateProfile { identity, .. }
                | DashPayTask::SendContactRequest { identity, .. }
                | DashPayTask::SendContactRequestWithProof { identity, .. }
                | DashPayTask::AcceptContactRequest { identity, .. }
                | DashPayTask::RejectContactRequest { identity, .. }
                | DashPayTask::CancelContactRequest { identity, .. }
                | DashPayTask::UpdateContactInfo { identity, .. } => identity,
                // A contact payment is paid from the wallet's Core funds.
                DashPayTask::SendPaymentToContact { .. }
                | DashPayTask::LoadProfile { .. }
                | DashPayTask::LoadContacts { .. }
                | DashPayTask::LoadContactsOffline { .. }
                | DashPayTask::LoadContactRequests { .. }
                | DashPayTask::FetchContactProfile { .. }
                | DashPayTask::FetchAvatar { .. }
                | DashPayTask::SearchProfiles { .. }
                | DashPayTask::LoadPaymentHistory { .. }
                | DashPayTask::RegisterDashPayAddresses { .. }
                | DashPayTask::DetectIncomingContactPayments { .. }
                | DashPayTask::GenerateAutoAcceptQrCode { .. } => return None,
            },
            // Identity tasks store the new balance themselves; a raw state
            // transition does not name its payer without decoding it.
            Self::IdentityTask(_)
            | Self::BroadcastStateTransition(_)
            | Self::ContestedResourceTask(_)
            | Self::CoreTask(_)
            | Self::SystemTask(_)
            | Self::PlatformInfo(_)
            | Self::GroveSTARKTask(_)
            | Self::WalletTask(_)
            | Self::ShieldedTask(_)
            | Self::MigrationTask(_)
            | Self::ReinitCoreClientAndSdk
            | Self::SwitchNetwork { .. }
            | Self::DiscoverDapiNodes { .. }
            | Self::None => return None,
        };
        Some(payer.identity.id())
    }
}

/// Identifies the operation that produced a backend-task error without retaining
/// the complete [`BackendTask`] in the UI result channel. Document operations
/// retain their query because the visible screen needs it for exact matching.
#[derive(Debug, Clone, PartialEq)]
pub enum BackendTaskContext {
    /// One concrete dispatch of an operation that may otherwise be identical to
    /// another in-flight task.
    Dispatched {
        dispatch_id: u64,
        operation: Box<BackendTaskContext>,
    },
    /// A complete document query.
    FetchDocuments(Box<DocumentQuery>),
    /// A paginated document query.
    FetchDocumentsPage(Box<DocumentQuery>),
    /// A refresh of all tracked token balances.
    TokenBalanceRefresh,
    /// A refresh of all tracked token balances after a token operation.
    TokenBalanceRefreshAfterOperation,
    /// A specific issuer’s draft may outlive its form.
    TokenCreatorDraft { network: Network, owner: Identifier },
    /// A status check or local save of the creator's registration attempt.
    TokenCreatorRegistration { network: Network },
    /// A DashPay social-profile update for one identity.
    DashPayProfileUpdate(Identifier),
    /// A direct contact-details write, including failures before its handler runs.
    DashPayContactInfoUpdate {
        identity_id: Identifier,
        contact_id: Identifier,
    },
    /// A read of an identity's contacts or contact requests.
    DashPayContactsLoad {
        network: Network,
        identity_id: Identifier,
        kind: crate::model::dashpay::ContactsLoadKind,
    },
    /// A Load Identity form's search or import.
    IdentityLoad,
    /// A top-up of one identity's balance.
    IdentityTopUp(Identifier),
    /// A perpetual-reward estimate for one identity-token pair.
    TokenRewardEstimate(IdentityTokenIdentifier),
    /// The destructive per-network database clear.
    ClearNetworkDatabase,
    /// One durable DPNS vote operation.
    DpnsVoteOperation {
        network: Network,
        operation_id: DpnsVoteOperationId,
    },
    /// The Settings "Restore from Previous Version" run.
    RestoreFromPreviousVersion,
    /// Saving the upgrade-backup retention policy.
    UpdateBackupRetention,
    /// The Settings "Refresh DAPI endpoints" run.
    DapiNodeDiscovery,
    /// A scheduled-vote sweep for one network.
    ScheduledVoteSweep { network: Network },
    /// The background contest + vote-state refresh; its failures are logged,
    /// never bannered.
    DpnsBackgroundRefresh { network: Network },
    /// A user-requested contest refresh.
    DpnsContestRefresh,
    /// A single schedule action, before its journal operation is resolved.
    DpnsScheduledVote { key: DpnsScheduledVoteKey },
    /// An optimistic edit of one durable scheduled target.
    DpnsScheduledVoteEdit { key: DpnsVoteTargetKey },
    /// Receive-address derivation for one wallet's deposit flow.
    GenerateReceiveAddress { seed_hash: WalletSeedHash },
    /// Live asset-lock builder ceiling query for one wallet.
    AssetLockMaxAmount {
        seed_hash: WalletSeedHash,
        snapshot_generation: u64,
        request_id: u64,
    },
    /// Core miner fee for an exact asset-lock funding amount.
    AssetLockFee {
        seed_hash: WalletSeedHash,
        lock_amount_duffs: u64,
        request_id: u64,
    },
    /// Spending-limit quote for one wallet and operation kind.
    SpendLimit {
        seed_hash: WalletSeedHash,
        kind: crate::model::spend_limit::SpendLimitKind,
        request_id: u64,
    },
    /// One HD-wallet or imported-key alias update.
    WalletRename(WalletTask),
    /// A wallet payment broadcast, bound to the network it was dispatched on.
    /// Its ambiguous-outcome error is adopted by a per-network watch, and the
    /// user may have switched networks before that error arrives.
    WalletPaymentBroadcast { network: Network },
    /// The detection pass for one identity's legacy-recovery offer.
    LegacyRecoveryCheck(Identifier),
    /// The restore of one identity's approved legacy-recovery items.
    LegacyRecoveryRestore(Identifier),
    /// The read of what is left of one identity's key budgets.
    KeyRemainingBudgets(Identifier),
    /// The raise of one identity key's limits.
    RaiseKeyLimits {
        identity_id: Identifier,
        key_id: dash_sdk::dpp::identity::KeyID,
    },
    /// Warming the identity-auth public-key cache for one wallet identity
    /// index, so a screen can tell its own failed warm from other errors.
    IdentityAuthPubkeyWarm {
        seed_hash: WalletSeedHash,
        identity_index: u32,
    },
    /// A network refresh of one identity.
    IdentityRefresh(Identifier),
    /// Adding a key (entered or wallet-derived) to one identity. The Add Key
    /// screen wraps it in a dispatch, since another screen's add of the same
    /// identity yields the same operation.
    IdentityKeyAdd(Identifier),
    /// Recovery outcomes stay bound to their dispatch network during navigation.
    LegacyRecoveryOnNetwork {
        network: Network,
        operation: Box<BackendTaskContext>,
    },
    /// An event one network's wallet backend raised from chain sync — a
    /// received payment, a balance push, Platform becoming reachable — rather
    /// than from a request. The backend outlives a switch away from its
    /// network, so this is the only record of the network the event belongs to.
    WalletSync { network: Network },
    /// A report `request` sent while still running on `network` — progress,
    /// a partial result, or one step's failure. It has no dispatch id of its
    /// own, so the request's sender stays on record until the request's own
    /// result arrives, and no screen's wait for that request ends on it:
    /// [`Self::operation`] leaves it wrapped, so it matches no request's
    /// context. `request` is `Unknown` when the report was sent outside a
    /// dispatch.
    Interim {
        network: Network,
        request: Box<BackendTaskContext>,
    },
    /// Building the context of a network the app switches to. Every failure
    /// of the switch, including a task that stops without a result, must
    /// release the app the switch is blocking.
    NetworkSwitch { network: Network },
    /// A known backend task that needs no finer UI correlation.
    Other,
    /// An error emitted without an originating backend task.
    Unknown,
}

impl BackendTaskContext {
    /// Bind tasks whose payload omits a network to their originating network,
    /// so late wallet, recovery and scheduled-vote results cannot affect
    /// another context.
    pub(crate) fn for_task_on(task: &BackendTask, network: Network) -> Self {
        match task {
            BackendTask::IdentityTask(
                IdentityTask::CheckLegacyRecovery { .. }
                | IdentityTask::RecoverLegacyIdentityData { .. },
            ) => Self::LegacyRecoveryOnNetwork {
                network,
                operation: Box::new(Self::from(task)),
            },
            BackendTask::ContestedResourceTask(ContestedResourceTask::EditScheduledDpnsVote(
                edit,
            )) => Self::DpnsScheduledVoteEdit {
                key: edit.key.clone(),
            },
            BackendTask::ContestedResourceTask(ContestedResourceTask::CastScheduledVote(
                vote,
                _,
            )) => Self::DpnsScheduledVote {
                key: DpnsScheduledVoteKey {
                    network,
                    voter_id: vote.voter_id,
                    contested_name: vote.contested_name.clone(),
                },
            },
            BackendTask::CoreTask(CoreTask::SendWalletPayment { .. }) => {
                Self::WalletPaymentBroadcast { network }
            }
            // The contact send broadcasts through `CoreTask::SendWalletPayment`
            // inside this task, so its result rides this context.
            BackendTask::DashPayTask(dashpay)
                if matches!(dashpay.as_ref(), DashPayTask::SendPaymentToContact { .. }) =>
            {
                Self::WalletPaymentBroadcast { network }
            }
            BackendTask::TokenTask(token) => match token.as_ref() {
                TokenTask::PrepareTokenCreation { owner, .. } => Self::TokenCreatorDraft {
                    network,
                    owner: *owner,
                },
                TokenTask::SubmitTokenCreation { prepared } => {
                    use dash_sdk::dpp::data_contract::accessors::v0::DataContractV0Getters;
                    Self::TokenCreatorDraft {
                        network,
                        owner: prepared.contract.owner_id(),
                    }
                }
                TokenTask::CheckTokenCreation | TokenTask::SaveConfirmedTokenCreation { .. } => {
                    Self::TokenCreatorRegistration { network }
                }
                _ => Self::from(task),
            },
            other => Self::from(other),
        }
    }

    /// The network an operation no screen dispatched runs on, or `None` when
    /// the context does not name one. The app's own sweeps and background
    /// refreshes, and the wallet backend's chain-sync events, have no sender
    /// on record, so this is the only record of the network their results
    /// belong to.
    pub(crate) fn undispatched_network(&self) -> Option<Network> {
        match self {
            Self::ScheduledVoteSweep { network }
            | Self::DpnsBackgroundRefresh { network }
            | Self::WalletSync { network }
            | Self::Interim { network, .. } => Some(*network),
            _ => None,
        }
    }

    /// The context of a report sent by a request still running: see
    /// [`Self::Interim`].
    pub(crate) fn interim(network: Network, request: BackendTaskContext) -> Self {
        Self::Interim {
            network,
            request: Box::new(request),
        }
    }

    /// The request an interim report was sent from, or `None` for a result.
    pub(crate) fn interim_request(&self) -> Option<&BackendTaskContext> {
        match self {
            Self::Interim { request, .. } => Some(request),
            _ => None,
        }
    }

    /// The network a payment broadcast was dispatched on, or `None` for every
    /// other operation.
    pub(crate) fn payment_broadcast_network(&self) -> Option<Network> {
        match self.operation() {
            Self::WalletPaymentBroadcast { network } => Some(*network),
            _ => None,
        }
    }

    pub(crate) fn for_dispatch(task: &BackendTask) -> Self {
        Self::Dispatched {
            dispatch_id: BACKEND_TASK_DISPATCH_ID.fetch_add(1, Ordering::Relaxed),
            operation: Box::new(Self::from(task)),
        }
    }

    /// The id of the one dispatch this context belongs to, or `None` for an
    /// undispatched task. Looks through the network binding of recovery tasks.
    pub(crate) fn dispatch_id(&self) -> Option<u64> {
        match self {
            Self::Dispatched { dispatch_id, .. } => Some(*dispatch_id),
            Self::LegacyRecoveryOnNetwork { operation, .. } => operation.dispatch_id(),
            // A mid-task report is not the request's arrival: the request's
            // sender stays on record until its own result takes it.
            Self::Interim { .. } => None,
            _ => None,
        }
    }

    /// Test seam: a dispatch context as a screen creates one.
    #[cfg(feature = "testing")]
    #[doc(hidden)]
    pub fn for_dispatch_for_test(task: &BackendTask) -> Self {
        Self::for_dispatch(task)
    }

    pub(crate) fn is_dpns_vote_task(&self) -> bool {
        matches!(
            self.operation(),
            Self::DpnsVoteOperation { .. }
                | Self::DpnsContestRefresh
                | Self::DpnsScheduledVote { .. }
                | Self::DpnsScheduledVoteEdit { .. }
                | Self::ScheduledVoteSweep { .. }
        )
    }

    /// Unique UI correlation for one task on its originating network.
    pub(crate) fn for_dispatch_on(task: &BackendTask, network: Network) -> Self {
        Self::Dispatched {
            dispatch_id: BACKEND_TASK_DISPATCH_ID.fetch_add(1, Ordering::Relaxed),
            operation: Box::new(Self::for_task_on(task, network)),
        }
    }

    /// The operation this context names, looking through its dispatch and
    /// network wrappers. A screen that matches on what finished, rather than
    /// on which of its own dispatches finished, compares this.
    pub(crate) fn operation(&self) -> &Self {
        match self {
            Self::Dispatched { operation, .. }
            | Self::LegacyRecoveryOnNetwork { operation, .. } => operation.operation(),
            operation => operation,
        }
    }

    pub(crate) fn contacts_load(
        &self,
    ) -> Option<(Network, Identifier, crate::model::dashpay::ContactsLoadKind)> {
        match self.operation() {
            Self::DashPayContactsLoad {
                network,
                identity_id,
                kind,
            } => Some((*network, *identity_id, *kind)),
            _ => None,
        }
    }

    pub(crate) fn is_dpns_contest_refresh(&self) -> bool {
        matches!(self.operation(), Self::DpnsContestRefresh)
    }

    pub(crate) fn is_fetch_documents(&self) -> bool {
        matches!(self.operation(), Self::FetchDocuments(_))
    }

    pub(crate) fn is_fetch_documents_page(&self) -> bool {
        matches!(self.operation(), Self::FetchDocumentsPage(_))
    }

    /// Identify the direct contact write through dispatch wrappers.
    pub(crate) fn dashpay_contact_info_target(&self) -> Option<(Identifier, Identifier)> {
        match self.operation() {
            Self::DashPayContactInfoUpdate {
                identity_id,
                contact_id,
            } => Some((*identity_id, *contact_id)),
            _ => None,
        }
    }

    pub(crate) fn dashpay_profile_update_identity(&self) -> Option<Identifier> {
        match self.operation() {
            Self::DashPayProfileUpdate(identity_id) => Some(*identity_id),
            _ => None,
        }
    }

    pub(crate) fn identity_top_up_identity(&self) -> Option<Identifier> {
        match self.operation() {
            Self::IdentityTopUp(identity_id) => Some(*identity_id),
            _ => None,
        }
    }

    pub(crate) fn dispatched_document_fetch(&self) -> bool {
        matches!(
            self,
            Self::Dispatched { operation, .. }
                if matches!(
                    operation.as_ref(),
                    Self::FetchDocuments(_) | Self::FetchDocumentsPage(_)
                )
        )
    }

    pub(crate) fn generated_receive_address_wallet(&self) -> Option<WalletSeedHash> {
        match self.operation() {
            Self::GenerateReceiveAddress { seed_hash } => Some(*seed_hash),
            _ => None,
        }
    }

    pub(crate) fn asset_lock_max_amount_request(&self) -> Option<(WalletSeedHash, u64, u64)> {
        match self.operation() {
            Self::AssetLockMaxAmount {
                seed_hash,
                snapshot_generation,
                request_id,
            } => Some((*seed_hash, *snapshot_generation, *request_id)),
            _ => None,
        }
    }

    pub(crate) fn asset_lock_fee_request(&self) -> Option<(WalletSeedHash, u64, u64)> {
        match self.operation() {
            Self::AssetLockFee {
                seed_hash,
                lock_amount_duffs,
                request_id,
            } => Some((*seed_hash, *lock_amount_duffs, *request_id)),
            _ => None,
        }
    }

    pub(crate) fn spend_limit_request(
        &self,
    ) -> Option<(
        WalletSeedHash,
        crate::model::spend_limit::SpendLimitKind,
        u64,
    )> {
        match self.operation() {
            Self::SpendLimit {
                seed_hash,
                kind,
                request_id,
            } => Some((*seed_hash, *kind, *request_id)),
            _ => None,
        }
    }

    pub(crate) fn wallet_rename_task(&self) -> Option<&WalletTask> {
        match self.operation() {
            Self::WalletRename(task) => Some(task),
            _ => None,
        }
    }

    /// The identity whose key budgets this operation read, or `None` for
    /// anything else.
    pub(crate) fn key_remaining_budgets_identity(&self) -> Option<Identifier> {
        match self.operation() {
            Self::KeyRemainingBudgets(identity_id) => Some(*identity_id),
            _ => None,
        }
    }

    /// The identity key whose limits this operation raised, or `None` for
    /// anything else.
    pub(crate) fn raise_key_limits_target(
        &self,
    ) -> Option<(Identifier, dash_sdk::dpp::identity::KeyID)> {
        match self.operation() {
            Self::RaiseKeyLimits {
                identity_id,
                key_id,
            } => Some((*identity_id, *key_id)),
            _ => None,
        }
    }

    /// The identity whose legacy-recovery offer this operation belongs to, or
    /// `None` for anything else. A screen showing the recovery affordance uses
    /// it to tell its own failed check or restore from any other task's error
    /// that happened to arrive while the screen was visible.
    pub(crate) fn legacy_recovery_identity(&self) -> Option<Identifier> {
        match self.operation() {
            Self::LegacyRecoveryCheck(identity_id) | Self::LegacyRecoveryRestore(identity_id) => {
                Some(*identity_id)
            }
            _ => None,
        }
    }

    /// The `(wallet, identity index)` whose auth public keys this operation
    /// warms, or `None` for anything else.
    pub(crate) fn identity_auth_pubkey_warm(&self) -> Option<(WalletSeedHash, u32)> {
        match self.operation() {
            Self::IdentityAuthPubkeyWarm {
                seed_hash,
                identity_index,
            } => Some((*seed_hash, *identity_index)),
            _ => None,
        }
    }

    /// The identity this operation refreshes from the network, or `None` for
    /// anything else.
    pub(crate) fn refreshed_identity(&self) -> Option<Identifier> {
        match self.operation() {
            Self::IdentityRefresh(identity_id) => Some(*identity_id),
            _ => None,
        }
    }

    /// The dispatch network for a recovery task, including explicitly wrapped dispatches.
    pub(crate) fn legacy_recovery_network(&self) -> Option<Network> {
        match self {
            Self::LegacyRecoveryOnNetwork { network, .. } => Some(*network),
            Self::Dispatched { operation, .. } => operation.legacy_recovery_network(),
            _ => None,
        }
    }
}

impl From<&BackendTask> for BackendTaskContext {
    fn from(task: &BackendTask) -> Self {
        match task {
            BackendTask::DocumentTask(task) => match task.as_ref() {
                DocumentTask::FetchDocuments(query) => {
                    Self::FetchDocuments(Box::new(query.clone()))
                }
                DocumentTask::FetchDocumentsPage(query) => {
                    Self::FetchDocumentsPage(Box::new(query.clone()))
                }
                _ => Self::Other,
            },
            BackendTask::TokenTask(task)
                if matches!(task.as_ref(), TokenTask::QueryMyTokenBalances) =>
            {
                Self::TokenBalanceRefresh
            }
            BackendTask::TokenTask(task)
                if matches!(task.as_ref(), TokenTask::RefreshBalancesAfterOperation) =>
            {
                Self::TokenBalanceRefreshAfterOperation
            }
            BackendTask::TokenTask(task) => match task.as_ref() {
                TokenTask::EstimatePerpetualTokenRewardsWithExplanation {
                    identity_id,
                    token_id,
                } => Self::TokenRewardEstimate(IdentityTokenIdentifier {
                    identity_id: *identity_id,
                    token_id: *token_id,
                }),
                _ => Self::Other,
            },
            BackendTask::DashPayTask(task) => match task.as_ref() {
                DashPayTask::LoadContacts { identity } => Self::DashPayContactsLoad {
                    network: identity.network,
                    identity_id: identity.identity.id(),
                    kind: crate::model::dashpay::ContactsLoadKind::Contacts,
                },
                DashPayTask::LoadContactRequests { identity } => Self::DashPayContactsLoad {
                    network: identity.network,
                    identity_id: identity.identity.id(),
                    kind: crate::model::dashpay::ContactsLoadKind::Requests,
                },
                DashPayTask::UpdateProfile { identity, .. } => {
                    Self::DashPayProfileUpdate(identity.identity.id())
                }
                DashPayTask::UpdateContactInfo {
                    identity,
                    contact_id,
                    ..
                } => Self::DashPayContactInfoUpdate {
                    identity_id: identity.identity.id(),
                    contact_id: *contact_id,
                },
                _ => Self::Other,
            },
            BackendTask::IdentityTask(
                IdentityTask::LoadIdentity(_)
                | IdentityTask::SearchIdentityFromWallet(..)
                | IdentityTask::SearchIdentitiesUpToIndex(..)
                | IdentityTask::SearchIdentityByDpnsName(..),
            ) => Self::IdentityLoad,
            BackendTask::IdentityTask(IdentityTask::CheckLegacyRecovery { identity_id }) => {
                Self::LegacyRecoveryCheck(*identity_id)
            }
            BackendTask::IdentityTask(IdentityTask::RecoverLegacyIdentityData {
                identity_id,
                ..
            }) => Self::LegacyRecoveryRestore(*identity_id),
            BackendTask::IdentityTask(IdentityTask::FetchKeyRemainingBudgets {
                identity_id,
                ..
            }) => Self::KeyRemainingBudgets(*identity_id),
            BackendTask::IdentityTask(IdentityTask::RaiseKeyLimits { identity, raise }) => {
                Self::RaiseKeyLimits {
                    identity_id: identity.identity.id(),
                    key_id: raise.key_id,
                }
            }
            BackendTask::IdentityTask(IdentityTask::RefreshIdentity(identity)) => {
                Self::IdentityRefresh(identity.identity.id())
            }
            BackendTask::IdentityTask(IdentityTask::TopUpIdentity(info)) => {
                Self::IdentityTopUp(info.qualified_identity.identity.id())
            }
            BackendTask::IdentityTask(IdentityTask::TopUpIdentityFromPlatformAddresses {
                identity,
                ..
            }) => Self::IdentityTopUp(identity.identity.id()),
            BackendTask::IdentityTask(
                IdentityTask::AddKeyToIdentity(identity, ..)
                | IdentityTask::AddDerivedKeyToIdentity { identity, .. },
            ) => Self::IdentityKeyAdd(identity.identity.id()),
            BackendTask::WalletTask(WalletTask::WarmIdentityAuthPubkeys {
                seed_hash,
                identity_index,
                ..
            }) => Self::IdentityAuthPubkeyWarm {
                seed_hash: *seed_hash,
                identity_index: *identity_index,
            },
            BackendTask::SystemTask(SystemTask::ClearNetworkDatabase) => Self::ClearNetworkDatabase,
            BackendTask::DiscoverDapiNodes { .. } => Self::DapiNodeDiscovery,
            BackendTask::ContestedResourceTask(
                ContestedResourceTask::SubmitDpnsVoteOperation {
                    operation, network, ..
                },
            ) => Self::DpnsVoteOperation {
                network: *network,
                operation_id: operation.id,
            },
            BackendTask::ContestedResourceTask(
                ContestedResourceTask::ReconcileDpnsVoteOperation(operation_id, network),
            ) => Self::DpnsVoteOperation {
                network: *network,
                operation_id: *operation_id,
            },
            BackendTask::ContestedResourceTask(ContestedResourceTask::QueryDPNSContests) => {
                Self::DpnsContestRefresh
            }
            BackendTask::MigrationTask(MigrationTask::RestoreFromPreviousVersion) => {
                Self::RestoreFromPreviousVersion
            }
            BackendTask::SystemTask(SystemTask::UpdateBackupRetention(_)) => {
                Self::UpdateBackupRetention
            }
            BackendTask::WalletTask(WalletTask::GenerateReceiveAddress { seed_hash }) => {
                Self::GenerateReceiveAddress {
                    seed_hash: *seed_hash,
                }
            }
            BackendTask::WalletTask(WalletTask::GetAssetLockMaxAmount {
                seed_hash,
                snapshot_generation,
                request_id,
            }) => Self::AssetLockMaxAmount {
                seed_hash: *seed_hash,
                snapshot_generation: *snapshot_generation,
                request_id: *request_id,
            },
            BackendTask::WalletTask(WalletTask::GetAssetLockFee {
                seed_hash,
                lock_amount_duffs,
                request_id,
            }) => Self::AssetLockFee {
                seed_hash: *seed_hash,
                lock_amount_duffs: *lock_amount_duffs,
                request_id: *request_id,
            },
            BackendTask::WalletTask(WalletTask::GetSpendLimit {
                seed_hash,
                kind,
                request_id,
            }) => Self::SpendLimit {
                seed_hash: *seed_hash,
                kind: *kind,
                request_id: *request_id,
            },
            BackendTask::WalletTask(
                task @ (WalletTask::RenameHdWallet { .. }
                | WalletTask::RenameSingleKeyWallet { .. }),
            ) => Self::WalletRename(task.clone()),
            BackendTask::SwitchNetwork { network, .. } => Self::NetworkSwitch { network: *network },
            _ => Self::Other,
        }
    }
}

#[derive(Debug, Clone)]
#[allow(clippy::large_enum_variant)]
pub enum BackendTaskSuccessResult {
    // General results
    None,
    CacheUpdated(CacheUpdate),
    NetworkDatabaseCleared {
        network: Network,
    },
    /// Outcome of the Settings "Restore from Previous Version" run.
    PreviousVersionRestored(crate::model::legacy_restore::LegacyRestoreSummary),
    Message(String), // Used for: placeholder messages for
    // not-yet-implemented functionality, and DashPay operations that would need their own typed variants.
    /// Progress updates during long-running operations (e.g. batch identity search).
    /// Sent mid-task with [`TaskResult::interim_success`], so the app routes
    /// them to the screen that started the task, in view or not, and to no
    /// screen once that screen is closed or its network switched away from —
    /// without creating a global banner at the app level (unlike `Message`).
    /// Screens may create a banner handle on first receipt and update it
    /// in-place on subsequent updates to avoid stacking.
    Progress {
        /// Human-readable progress message
        message: String,
        /// Current step (1-based)
        current: u32,
        /// Total steps
        total: u32,
    },
    WalletPayment {
        txid: String,
        /// List of (address, amount) pairs for each recipient
        recipients: Vec<(String, u64)>,
        total_amount: u64,
    },

    // Specific results
    Documents(Documents),
    BroadcastedDocument(Document),
    CoreItem(CoreItem),
    RegisteredIdentity(QualifiedIdentity, FeeResult),
    ToppedUpIdentity(QualifiedIdentity, FeeResult),
    /// A scheduled-vote sweep finished without a query, identity or Platform
    /// failure. The app uses this acknowledgement to retire a preserved
    /// migration eligibility cutoff only after the recovery attempt succeeds.
    ScheduledVoteSweepCompleted {
        network: Network,
        preserve_eligibility_since_ms: Option<u64>,
    },
    DpnsVoteOperationUpdated {
        network: Network,
        operation_id: DpnsVoteOperationId,
    },
    ScheduledVotesCleared(Vec<DpnsScheduledVoteClearOutcome>),
    /// The scheduled votes that the `CastDueScheduledVotes` sweep is about to
    /// cast this cycle, so the Scheduled Votes screen can mark them in progress.
    ScheduledVotesInProgress(Vec<ScheduledDPNSVote>),
    FetchedContract(DataContract),
    FetchedContractWithTokenPosition(
        DataContract,
        dash_sdk::dpp::data_contract::TokenContractPosition,
    ),
    FetchedContracts(Vec<Option<DataContract>>),
    PageDocuments(IndexMap<Identifier, Option<Document>>, Option<Start>),
    DescriptionsByKeyword(Vec<ContractDescriptionInfo>, Option<Start>),
    TokenEstimatedNonClaimedPerpetualDistributionAmountWithExplanation(
        IdentityTokenIdentifier,
        TokenAmount,
        distribution_function::evaluate_interval::IntervalEvaluationExplanation,
    ),
    ContractsWithDescriptions(
        BTreeMap<Identifier, (Option<ContractDescriptionInfo>, Vec<TokenInfo>)>,
    ),
    ActiveGroupActions(IndexMap<Identifier, (GroupContractPosition, GroupAction)>),
    TokenPricing {
        token_id: Identifier,
        prices: Option<TokenPricingSchedule>,
    },
    UpdatedThemePreference(crate::ui::theme::ThemeMode),
    /// The upgrade-backup retention policy was saved and applied.
    UpdatedBackupRetention {
        /// The policy now in effect.
        retention: crate::model::backup_retention::BackupRetention,
        /// Expired backups deleted under the new policy.
        deleted: usize,
        /// Why some expired backups could not be deleted; they are retried the next
        /// time wallet data opens.
        cleanup_failure: Option<Arc<TaskError>>,
    },
    PlatformInfo(PlatformInfoTaskResult),

    // DashPay related results
    DashPayProfile(crate::model::dashpay::ProfileSnapshot),
    DashPayContactProfile(Option<Document>), // Contact's public profile document
    DashPayProfileSearchResults(Vec<(Identifier, Option<Document>, String)>), // Search results: (identity_id, profile_document, username)
    DashPayContactRequests {
        /// The identity the requests were loaded for. An identity switch cannot
        /// cancel an in-flight load, so the consumer must drop a result whose
        /// identity is no longer the selected one.
        identity: Identifier,
        incoming: Vec<(Identifier, Document)>, // (request_id, document)
        outgoing: Vec<(Identifier, Document)>, // (request_id, document)
    },
    DashPayContacts(Vec<Identifier>), // List of contact identity IDs
    DashPayContactsWithInfo {
        /// The identity the contacts were loaded for — see
        /// [`BackendTaskSuccessResult::DashPayContactRequests`].
        identity: Identifier,
        contacts: Vec<ContactData>,
    },
    DashPayPaymentHistory(Vec<(String, String, u64, bool, String)>), // (tx_id, contact_name, amount, is_incoming, memo)
    DashPayProfileUpdated(crate::model::dashpay::ProfileSnapshot),
    DashPayContactRequestSent(String), // Username or ID of recipient
    DashPayContactRequestAccepted(Identifier), // Request ID that was accepted
    DashPayContactRequestRejected(Identifier), // Request ID that was rejected
    DashPayContactRequestCancelled(Identifier), // Request ID whose sent request was withdrawn
    DashPayContactAlreadyEstablished {
        request_id: Identifier,
        contact_id: Identifier,
    },
    DashPayContactInfoUpdated {
        /// Identity that owns the encrypted `contactInfo` document.
        identity: Identifier,
        /// Contact whose private details were updated.
        contact_id: Identifier,
    },
    DashPayPaymentSent(String, String, u64), // (recipient, address, amount in duffs)
    /// Result of a [`FetchAvatar`](crate::backend_task::dashpay::DashPayTask::FetchAvatar):
    /// the validated image bytes for `url`, or `None` when the fetch failed. Routed
    /// into the screen's avatar fetch cache keyed by `url`.
    DashPayAvatar {
        url: String,
        bytes: Option<Vec<u8>>,
    },
    /// Received outputs the `EventBridge` saw on a freshly-detected wallet
    /// transaction. The app dispatches `DetectIncomingContactPayments` for
    /// these — the backend resolves each against the per-identity DashPay
    /// address map and records the ones that match a contact. Non-DashPay
    /// outputs are silently ignored, so this carries every received output.
    DashPayIncomingDetected(Vec<crate::model::dashpay::DetectedIncomingOutput>),
    /// Platform became reachable (masternode list `Synced`), so the wallet
    /// backend asked the frame loop to start the automatic all-wallets identity
    /// discovery sweep. Emitted once per SPV session from the `CoordinatorGate`
    /// fire; the app responds by calling
    /// [`queue_all_wallets_identity_discovery`](crate::context::AppContext::queue_all_wallets_identity_discovery).
    PlatformReadyDiscoverIdentities,
    /// Auto-accept contact QR payload, ready to render. The proof is built
    /// through the JIT chokepoint in the backend so the UI never touches a seed.
    DashPayAutoAcceptQrCode(String),
    GeneratedZKProof(ProofDataOutput),
    VerifiedZKProof(bool, ProofDataOutput),
    GeneratedReceiveAddress {
        seed_hash: WalletSeedHash,
        address: String,
    },
    /// An HD wallet's alias was renamed and persisted to the wallet-meta
    /// sidecar. Carries the new alias so the screen updates its in-memory label
    /// only after the write succeeds.
    WalletAliasRenamed {
        seed_hash: WalletSeedHash,
        alias: String,
    },
    /// An imported single-key wallet's alias was renamed and persisted to the
    /// single-key sidecar. Carries the new alias so the screen updates its
    /// in-memory label only after the write succeeds.
    SingleKeyAliasRenamed {
        address: String,
        alias: String,
    },
    /// The wallet's tracked asset locks, read off the UI thread through the
    /// upstream `AssetLockManager`. Carries the `seed_hash` so screens cache
    /// and match the result per wallet.
    TrackedAssetLocks {
        seed_hash: WalletSeedHash,
        locks: Vec<platform_wallet::wallet::asset_lock::tracked::TrackedAssetLock>,
    },
    /// Largest asset-lock credit output the live upstream builder accepts.
    AssetLockMaxAmount {
        seed_hash: WalletSeedHash,
        snapshot_generation: u64,
        request_id: u64,
        amount_duffs: u64,
        observed_inputs: crate::wallet_backend::AssetLockInputState,
        is_partial: bool,
    },
    /// Core miner fee for an exact asset-lock funding amount.
    AssetLockFee {
        seed_hash: WalletSeedHash,
        lock_amount_duffs: u64,
        request_id: u64,
        fee_duffs: u64,
        observed_inputs: crate::wallet_backend::AssetLockInputState,
    },
    /// The largest amount, in credits, the upstream builder for `kind`
    /// accepts from the wallet.
    SpendLimit {
        seed_hash: WalletSeedHash,
        kind: crate::model::spend_limit::SpendLimitKind,
        request_id: u64,
        max_credits: u64,
        /// For a Core send, what the Max was proven against; prices the fee
        /// shown beside it.
        core_fee: Option<crate::model::spend_limit::CoreSendQuoteFee>,
    },
    /// Platform address balances fetched from Platform
    PlatformAddressBalances {
        seed_hash: WalletSeedHash,
        /// Map of platform address to (balance, nonce)
        balances: BTreeMap<PlatformAddress, (u64, u32)>,
        /// Network the balances were fetched from
        network: Network,
    },
    /// Pushed by the coordinator after each automatic platform-address sync pass.
    ///
    /// Carries per-wallet per-address funds as raw 20-byte P2PKH hashes so
    /// `EventBridge` (which does not know the network) can populate the result
    /// without coupling to the wallet model. `AppState` routes this to
    /// `AppContext::apply_platform_address_push` which converts the hashes to
    /// `dashcore::Address` and writes them into each wallet's
    /// `platform_address_info`, keeping the per-address tab current
    /// without a manual Refresh.
    PlatformAddressSyncPushed {
        /// Per-wallet owned-address balance updates.
        /// See [`PlatformAddressUpdates`] for the entry layout.
        updates: PlatformAddressUpdates,
    },
    /// Platform credits transferred between addresses
    PlatformCreditsTransferred {
        seed_hash: WalletSeedHash,
    },
    /// Platform address funded from asset lock
    PlatformAddressFunded {
        seed_hash: WalletSeedHash,
    },
    /// Withdrawal from Platform address to Core initiated
    PlatformAddressWithdrawal {
        seed_hash: WalletSeedHash,
    },
    /// A private key derived for on-screen display/export, wrapped in
    /// [`Secret`](crate::model::secret::Secret) end-to-end. The seed never
    /// leaves the backend; only the requested WIF crosses to the UI, which
    /// already shows it on screen (same trust boundary).
    WalletKeyForDisplay {
        seed_hash: WalletSeedHash,
        derivation_path: DerivationPath,
        /// The derived private key as a WIF string, zeroize-on-drop.
        wif: crate::model::secret::Secret,
    },
    /// A fresh Platform (DIP-17/18) receive address generated via the JIT
    /// chokepoint. The seed never leaves the backend; only the Bech32m-encoded
    /// address string crosses to the UI.
    GeneratedPlatformReceiveAddress {
        seed_hash: WalletSeedHash,
        /// The Bech32m-encoded Platform address (DIP-18).
        address: String,
    },
    /// The identity-authentication public-key cache was warmed for
    /// `identity_index` (a completion signal — carries no key material). The
    /// chooser re-reads the now-warm cache on the next frame.
    IdentityAuthPubkeysWarmed {
        identity_index: u32,
    },
    /// A message signed with a wallet-derived key via the JIT chokepoint. Only
    /// the public Base64 signature crosses to the UI — the seed and the derived
    /// private key never leave the backend.
    WalletMessageSigned {
        seed_hash: WalletSeedHash,
        derivation_path: DerivationPath,
        /// The Base64-encoded signature (a public artifact, not a secret).
        signature: String,
    },
    /// An identity private key derived for on-screen display/export, fetched
    /// JIT from the vault (`InVault`). The key bytes never become resident;
    /// only the WIF (zeroize-on-drop) crosses to the UI.
    IdentityKeyForDisplay {
        identity_id: dash_sdk::platform::Identifier,
        target: crate::model::qualified_identity::PrivateKeyTarget,
        key_id: dash_sdk::dpp::identity::KeyID,
        /// The identity private key as a WIF string, zeroize-on-drop.
        wif: crate::model::secret::Secret,
    },
    /// A message signed with a vault-backed identity key via the JIT
    /// chokepoint. Only the public Base64 signature crosses to the UI.
    IdentityMessageSigned {
        identity_id: dash_sdk::platform::Identifier,
        target: crate::model::qualified_identity::PrivateKeyTarget,
        key_id: dash_sdk::dpp::identity::KeyID,
        /// The Base64-encoded signature (a public artifact, not a secret).
        signature: String,
    },

    // Token operation results (replacing string messages)
    PausedTokens(FeeResult),
    ResumedTokens(FeeResult),
    MintedTokens(FeeResult),
    BurnedTokens(FeeResult),
    FrozeTokens(FeeResult),
    UnfrozeTokens(FeeResult),
    TransferredTokens(FeeResult),
    PurchasedTokens(FeeResult),
    SetTokenPrice(FeeResult),
    DestroyedFrozenFunds(FeeResult),
    ClaimedTokens(FeeResult),
    /// The once-per-identity claim note of this pair was forgotten.
    OncePerIdentityClaimHintCleared(IdentityTokenIdentifier),
    /// The config item that was updated, the fee, and whether the update took
    /// effect or was recorded as a group proposal.
    UpdatedTokenConfig(String, FeeResult, crate::model::token::ConfigUpdateOutcome),
    FetchedTokenBalances {
        read_identities: Vec<Identifier>,
    },
    SavedToken,

    // Identity operation results (replacing string messages)
    AddedKeyToIdentity(FeeResult),
    TransferredCredits(FeeResult),
    WithdrewFromIdentity(FeeResult),
    RegisteredDpnsName {
        outcome: crate::model::dpns::DpnsRegistrationOutcome,
        fee_result: FeeResult,
    },
    RemovedIdentities {
        network: Network,
        identity_ids: Vec<Identifier>,
        associated_cleanup_failed: bool,
        /// Set when owner-scoped sidecar cleanup failed or was skipped by an
        /// earlier removal failure. The durable manifest keeps it retryable.
        local_data_cleanup_failed: bool,
        /// Set when the primary identity's, the associated voter identity's,
        /// or both ones' cleanup failed strictly after they were already
        /// delisted (index removal succeeded), so removal itself is done and
        /// irreversible; only a k/v drain — which includes, but is not limited
        /// to, the vault-key delete — is unfinished.
        ///
        /// `true` means every identity named in `identity_ids` is already gone
        /// from every screen and there is no "try again" affordance left for
        /// the user to reach one with. It does NOT establish that key material
        /// is still present: the step that failed may be the scope purge for a
        /// keyless identity, whose cleanup manifest names no placements. Nor
        /// does it establish that the residue will be gone by the next launch:
        /// the boot sweep is best-effort, skipped while a storage update runs,
        /// and retains the manifest whenever the purge or vault delete fails
        /// again. Callers may promise another automatic attempt; they may not
        /// promise presence or completion.
        cleanup_deferred: bool,
    },
    RefreshedIdentity(QualifiedIdentity),
    LoadedIdentity {
        identity: QualifiedIdentity,
        /// What the requester needs to know about a save that landed.
        warning: Option<error::IdentitySaveWarning>,
    },
    /// This identity's keys were sealed under a password (opt-in).
    /// The `count` keys newly sealed (0 when the task was an idempotent re-run
    /// over an already-protected identity).
    IdentityKeysProtected {
        /// The identity whose keys are now password-protected.
        identity_id: Identifier,
        /// How many keys this run newly sealed Tier-2.
        count: usize,
    },
    /// This identity's key protection was removed (opt-out); signing
    /// is prompt-free again.
    IdentityKeysUnprotected {
        /// The identity whose key protection was removed.
        identity_id: Identifier,
    },
    /// Both fee pots of a contract, as Platform holds them.
    ContractFeePots {
        contract_id: Identifier,
        contract: Arc<dash_sdk::platform::DataContract>,
        pots: dash_sdk::platform::contract_fee_pots::ContractFeePots,
        /// The seated moderation team, which claims an elected contract's
        /// moderators pot instead of its interim team.
        seated_moderators: crate::model::contract_fee_pots::SeatedModerators,
    },
    /// A contract fee pot was paid out. `claimant_balance` is the claiming
    /// identity's balance after the claim, `remaining_credits` what is left
    /// in the pot.
    ContractFeesClaimed {
        contract_id: Identifier,
        pot: dash_sdk::dpp::data_contract::document_type::action_fees::ContractFeePot,
        claimant_balance: Option<dash_sdk::dpp::fee::Credits>,
        remaining_credits: dash_sdk::dpp::fee::Credits,
    },
    /// What is left of the budgets of an identity's keys, one entry per
    /// requested key: `Some(credits)` for a budgeted key (zero means spent),
    /// `None` for a key without a budget.
    IdentityKeyRemainingBudgets {
        identity_id: Identifier,
        budgets: std::collections::BTreeMap<
            dash_sdk::dpp::identity::KeyID,
            Option<dash_sdk::dpp::fee::Credits>,
        >,
    },
    /// The limits of an identity key were raised; `key` is the key as
    /// Platform now stores it.
    IdentityKeyLimitsRaised {
        identity_id: Identifier,
        key: dash_sdk::dpp::identity::IdentityPublicKey,
    },
    /// What the preserved legacy database could restore for this identity.
    /// Descriptors only — public key metadata, never key bytes. An empty plan
    /// means there is nothing to offer and the recovery affordance stays hidden.
    LegacyRecoveryCandidates {
        /// The identity the plan was computed for.
        identity_id: Identifier,
        /// Restorable candidates plus the items this flow cannot restore.
        plan: crate::model::legacy_recovery::RecoveryPlan,
    },
    /// A legacy-recovery run finished. `applied` empty means the approved items
    /// were all already back in place, so nothing was written.
    LegacyRecoveryCompleted {
        /// The identity that was recovered into.
        identity_id: Identifier,
        /// Items restored into the stored record.
        applied: Vec<crate::model::legacy_recovery::RecoveryItemDescriptor>,
        /// Approved items that were no longer missing when the run executed.
        skipped_stale: Vec<crate::model::legacy_recovery::RecoveryItemDescriptor>,
        /// Legacy items this flow cannot restore, each with its reason.
        excluded: Vec<(
            crate::model::legacy_recovery::RecoveryItemDescriptor,
            crate::model::legacy_recovery::ExclusionReason,
        )>,
    },

    // Document operation results (replacing string messages)
    DeletedDocument(Identifier, FeeResult),
    ReplacedDocument(Identifier, FeeResult),
    TransferredDocument(Identifier, FeeResult),
    PurchasedDocument(Identifier, FeeResult),
    SetDocumentPrice(Identifier, FeeResult),

    // Contract operation results (replacing string messages)
    UpdatedContract(FeeResult),
    RemovedContract,
    FetchedNonce,
    RegisteredContract(FeeResult),
    RegisteredTokenContract,
    TokenCreationPrepared(Box<crate::model::token_creator::registration::PreparedRegistration>),
    TokenCreationOutcome(Box<crate::model::token_creator::registration::RegistrationOutcome>),
    SavedContract,
    ContractNotFound,
    TokenNotFound,
    ProofErrorLogged,
    /// Contract was saved to the local database despite a proof verification error.
    /// Sent by `register_data_contract` / `update_data_contract` when the contract was
    /// successfully fetched from Platform and stored after a `DriveProofError`.
    ContractSavedAfterProofError,

    // Wallet operation results (replacing string messages)
    RefreshedWallet {
        /// Set when Core refresh succeeded but the Platform balance sync
        /// failed; carries the typed error for the banner's details panel.
        warning: Option<Arc<TaskError>>,
    },

    // DPNS operation results (replacing string messages)
    ScheduledVotes,
    /// A contest refresh on `network` stored fresh contests and vote states.
    /// Sent mid-task, without the dispatch context, so the network is the
    /// only record of where it belongs.
    RefreshedDpnsContests {
        network: Network,
    },
    RefreshedOwnedDpnsNames,

    // Identity username results (Stream U)
    /// Result of an availability check for `label`.
    UsernameAvailability {
        label: String,
        availability: crate::model::dpns_usernames::UsernameAvailability,
        /// The community vote fee registering `label` pays now, in credits;
        /// 0 when it opens or joins no vote.
        contest_fund: u64,
    },
    /// Every loaded identity's username requests were refreshed and stored.
    MyUsernameRequestsRefreshed,
    /// A device-only username preference (main name, dismissal, seen banner) was saved.
    UsernamePreferencesSaved,

    // Broadcast results
    BroadcastedStateTransition,

    // Mining results (dev mode, Regtest/Devnet only)
    MineBlocksSuccess(u64),

    // Shielded pool results (one per surviving op; sync/init/nullifier-scan
    // are owned by the upstream coordinator now and carry no DET result).
    ShieldedCreditsShielded {
        seed_hash: WalletSeedHash,
        amount: u64,
    },
    ShieldedTransferComplete {
        seed_hash: WalletSeedHash,
        amount: u64,
    },
    ShieldedCreditsUnshielded {
        seed_hash: WalletSeedHash,
        amount: u64,
    },
    /// A shield from the Core wallet went through. `amount` is the credits
    /// shielded, or `None` when the app cannot vouch for the exact figure.
    ShieldedFromAssetLock {
        seed_hash: WalletSeedHash,
        amount: Option<u64>,
    },
    ShieldedWithdrawalComplete {
        seed_hash: WalletSeedHash,
        amount: u64,
    },

    /// Core RPC client and SDK were successfully rebuilt (e.g. after password change).
    CoreClientReinitialized,

    /// A new network context was created asynchronously during a network switch.
    NetworkContextRegistered {
        network: Network,
        context: Arc<AppContext>,
    },

    /// A new network context finished its asynchronous network switch setup.
    NetworkContextCreated {
        network: Network,
        context: Arc<AppContext>,
        spv_started: bool,
    },

    /// Fresh DAPI node addresses discovered from the DCG service.
    DapiNodesDiscovered {
        network: Network,
        count: usize,
        addresses_csv: String,
    },

    /// An asset-lock funding transaction was broadcast successfully.
    AssetLockBroadcast {
        txid: String,
    },

    /// DashPay contact receiving addresses were registered for an identity.
    DashPayAddressesRegistered {
        addresses: usize,
        contacts: usize,
        errors: usize,
    },

    /// Identities were discovered and loaded from a wallet by index search.
    IdentitiesLoaded {
        count: u32,
    },
}

impl BackendTaskSuccessResult {
    /// The network a contest refresh ran on, or `None` for every other
    /// result. The refresh sends this result mid-task, without its dispatch
    /// context, so it is how the app tells a previous network's refresh apart.
    pub(crate) fn dpns_contests_refresh_network(&self) -> Option<Network> {
        match self {
            Self::RefreshedDpnsContests { network } => Some(*network),
            _ => None,
        }
    }

    fn contains_dapi_reachability_failure(&self) -> bool {
        match self {
            Self::RefreshedWallet { warning } => warning
                .as_ref()
                .is_some_and(|error| error.contains_dapi_reachability_failure()),
            _ => false,
        }
    }

    fn contextualize_dapi_availability(self, availability: DapiAddressAvailability) -> Self {
        match self {
            Self::RefreshedWallet { warning } => Self::RefreshedWallet {
                warning: warning
                    .map(|error| error.contextualize_shared_dapi_availability(availability)),
            },
            other => other,
        }
    }
}

impl AppContext {
    /// Tell screens that cached data of `domain` changed on this network.
    /// Never fails the task behind it: the task's own result follows whatever
    /// happens here, and a frame loop gone at shutdown or after a network
    /// switch is no reason to report work the network has already accepted
    /// as failed. A lost notification is logged.
    pub(crate) async fn notify_cache_changed(
        &self,
        domain: CacheDomain,
        sender: &SenderAsync<TaskResult>,
    ) {
        let update = CacheUpdate {
            network: self.network,
            domain,
        };
        if sender.send(TaskResult::CacheUpdated(update)).await.is_err() {
            tracing::warn!(?update, "No frame loop took the cache notification");
        }
    }

    /// Run backend tasks sequentially
    pub async fn run_backend_tasks_sequential(
        self: &Arc<Self>,
        tasks: Vec<BackendTask>,
        sender: SenderAsync<TaskResult>,
    ) -> Vec<Result<BackendTaskSuccessResult, TaskError>> {
        let mut results = Vec::new();
        for task in tasks {
            results.push(self.run_backend_task(task, sender.clone()).await);
        }
        results
    }

    /// Run backend tasks concurrently
    pub async fn run_backend_tasks_concurrent(
        self: &Arc<Self>,
        tasks: Vec<BackendTask>,
        sender: SenderAsync<TaskResult>,
    ) -> Vec<Result<BackendTaskSuccessResult, TaskError>> {
        let futures = tasks
            .into_iter()
            .map(|task| {
                let cloned_self = Arc::clone(self);
                let cloned_sender = sender.clone();
                async move { cloned_self.run_backend_task(task, cloned_sender).await }
            })
            .collect::<Vec<_>>();

        // Wait for all to finish before returning
        join_all(futures).await
    }

    pub async fn run_backend_task(
        self: &Arc<Self>,
        task: BackendTask,
        sender: SenderAsync<TaskResult>,
    ) -> Result<BackendTaskSuccessResult, TaskError> {
        let uses_wallet_backend_sdk = matches!(
            &task,
            BackendTask::WalletTask(_) | BackendTask::ShieldedTask(_)
        );
        let task_sdk = self.sdk.load_full();
        let fee_payer = task.fee_payer();
        let result = self
            .run_backend_task_inner(task, sender.clone(), task_sdk.as_ref())
            .await;
        // Recovery confirms the payment even when the local token cache cannot be saved.
        let fee_payer = match &result {
            Ok(BackendTaskSuccessResult::TokenCreationOutcome(outcome)) => (outcome.record.status
                == RegistrationStatus::Confirmed)
                .then_some(outcome.record.owner),
            _ => fee_payer,
        };
        // The inner run has dropped every guard and claim the task held, so the
        // balance read below delays neither the result nor a retry of the action.
        if let (Ok(_), Some(payer)) = (&result, fee_payer) {
            self.spawn_fee_payer_balance_refresh(Arc::clone(&task_sdk), payer, sender);
        }

        if uses_wallet_backend_sdk {
            result
        } else {
            contextualize_dapi_result(result, || {
                DapiAddressAvailability::from_sdk(task_sdk.as_ref())
            })
        }
    }

    async fn run_backend_task_inner(
        self: &Arc<Self>,
        task: BackendTask,
        sender: SenderAsync<TaskResult>,
        sdk: &dash_sdk::Sdk,
    ) -> Result<BackendTaskSuccessResult, TaskError> {
        // Refuse a shielded fund movement while shielded operations are
        // unavailable BEFORE `ensure_wallet_backend` runs. That bootstrap does
        // real work for any wallet-touching task — building the backend and, for
        // every loaded wallet, materializing the HD seed, registering upstream,
        // and binding Orchard — none of which should happen for an op the app
        // will refuse anyway. `is_available` is side-effect-free (config read, no
        // lock/await/secret), so it is safe to call before backend init. The
        // in-handler gate in `run_shielded_task` stays as the authoritative check.
        if let BackendTask::ShieldedTask(_) = &task
            && let Some(error) = shielded::shielded_operations_unavailable_error(self)
        {
            return Err(error);
        }

        let _contact_request_claim = match dashpay_request_id(&task) {
            Some(request_id) => match self.try_claim_contact_request_action(request_id) {
                Some(claim) => Some(claim),
                None => {
                    return Err(TaskError::DashPayContactRequestActionFailed {
                        request_id,
                        source: Box::new(TaskError::DashPayContactRequestActionInProgress),
                    });
                }
            },
            None => None,
        };

        // A dispatched identity load is recorded `Submitted` before this task
        // exists, and only the load's own claim closes that record out. Both gates
        // below return before the load ever reaches `load_identity`, so without a
        // backstop the record would stay outstanding for the rest of the session and
        // the screen gating on it stuck on "Loading…". Held for the whole task: it
        // covers every way a load can end before its claim, not just these two.
        let _load_dispatch = identity_load_ticket(&task)
            .map(|(identity_id, token)| self.backstop_identity_load(identity_id, token));

        // Wallet/identity/DashPay/core/shielded flows go through
        // `WalletBackend`. Build it lazily on first such task (idempotent) —
        // this is where the `AppState`-owned `TaskResult` sender is available.
        // Every wallet-touching family wires the backend on first use, so
        // this mirrors `is_wallet_touching` directly.
        if is_wallet_touching(&task)
            && let Err(e) = self.ensure_wallet_backend(sender.clone()).await
        {
            // A storage-open failure (data written by a newer/incompatible app
            // build, or an unwritable data folder) is terminal — retrying won't
            // help and the generic "deferred" banner is misleading. Surface
            // those variants so the user sees the actionable message; every
            // other init error is a transient deferral the cold-boot bridge
            // retries.
            if is_terminal_storage_open_error(&e) {
                return Err(match dashpay_contact_info_target(&task) {
                    Some((identity_id, contact_id)) => TaskError::DashPayContactInfoActionFailed {
                        identity_id,
                        contact_id,
                        source: Box::new(e),
                    },
                    None => e,
                });
            }
            tracing::warn!(error = %e, "Wallet backend initialization deferred");
        }

        // Short-circuit wallet-touching tasks while the cold-start
        // migration is mid-flight. Reaching the SDK before the legacy
        // drain finishes either races on partially-mirrored sidecars
        // or produces a misleading SDK timeout. `WalletStorageNotReady`
        // is a typed, user-friendly variant whose banner mirrors the
        // migration banner ("data is still being updated").
        if is_wallet_touching(&task) && self.migration_status().state().is_in_progress() {
            tracing::debug!(
                target = "migration::gate",
                task = ?task,
                "Short-circuiting wallet-touching task — migration in progress",
            );
            // A guarded DashPay contact action carries its request ID, and a
            // contact details write its owner and contact, so the Identity Hub
            // releases only that action's in-flight guard. Every other
            // wallet-touching task names none and keeps the bare variant. All
            // surface the same user-facing banner — both envelopes forward their
            // source's `Display`.
            if let Some((identity_id, contact_id)) = dashpay_contact_info_target(&task) {
                return Err(TaskError::DashPayContactInfoActionFailed {
                    identity_id,
                    contact_id,
                    source: Box::new(TaskError::WalletStorageNotReady),
                });
            }
            return match dashpay_request_id(&task) {
                Some(request_id) => Err(TaskError::DashPayContactRequestActionFailed {
                    request_id,
                    source: Box::new(TaskError::WalletStorageNotReady),
                }),
                None => Err(TaskError::WalletStorageNotReady),
            };
        }

        match task {
            BackendTask::ContractTask(contract_task) => {
                Ok(self.run_contract_task(*contract_task, sdk, sender).await?)
            }
            BackendTask::ContestedResourceTask(contested_resource_task) => Ok(self
                .run_contested_resource_task(contested_resource_task, sdk, sender)
                .await?),
            BackendTask::IdentityTask(identity_task) => {
                Ok(self.run_identity_task(identity_task, sdk, sender).await?)
            }
            BackendTask::DocumentTask(document_task) => {
                Ok(self.run_document_task(*document_task, sdk).await?)
            }
            BackendTask::CoreTask(core_task) => Ok(self.run_core_task(core_task).await?),
            BackendTask::DashPayTask(dashpay_task) => {
                Ok(self.run_dashpay_task(*dashpay_task, sdk).await?)
            }
            BackendTask::BroadcastStateTransition(state_transition) => Ok(self
                .broadcast_state_transition(state_transition, sdk)
                .await?),
            BackendTask::TokenTask(token_task) => {
                Ok(self.run_token_task(*token_task, sdk, sender).await?)
            }
            BackendTask::SystemTask(system_task) => {
                Ok(self.run_system_task(system_task, sender).await?)
            }
            BackendTask::PlatformInfo(platform_info_task) => {
                Ok(self.run_platform_info_task(platform_info_task, sdk).await?)
            }
            BackendTask::GroveSTARKTask(grovestark_task) => {
                Ok(grovestark::run_grovestark_task(grovestark_task, sdk).await?)
            }
            BackendTask::WalletTask(wallet_task) => Ok(self.run_wallet_task(wallet_task).await?),
            BackendTask::ShieldedTask(shielded_task) => {
                Ok(self.run_shielded_task(shielded_task).await?)
            }
            BackendTask::MigrationTask(migration_task) => {
                Ok(self.run_migration_task(migration_task).await?)
            }
            BackendTask::ReinitCoreClientAndSdk => {
                self.rebuild_connection().await?;
                Ok(BackendTaskSuccessResult::CoreClientReinitialized)
            }
            BackendTask::SwitchNetwork { network, start_spv } => {
                self.run_switch_network(network, start_spv, sender, |context, sender| async move {
                    context.ensure_wallet_backend_and_start_spv(sender).await
                })
                .await
            }
            BackendTask::DiscoverDapiNodes { network } => {
                let devnet_name = self
                    .config
                    .read()
                    .map_err(|_| TaskError::LockPoisoned {
                        resource: "NetworkConfig",
                    })?
                    .devnet_name
                    .clone();
                let (count, addresses_csv) =
                    dapi_discovery::discover_and_format(network, devnet_name.as_deref()).await?;
                Ok(BackendTaskSuccessResult::DapiNodesDiscovered {
                    network,
                    count,
                    addresses_csv,
                })
            }
            BackendTask::None => Ok(BackendTaskSuccessResult::None),
        }
    }

    /// Test seam: keep every network switch dispatched from this context
    /// pending at its first line until the returned guard is dropped. Lets a
    /// test act while the outgoing network is provably still the active one.
    #[cfg(feature = "testing")]
    pub async fn test_hold_network_switch(&self) -> tokio::sync::MutexGuard<'_, ()> {
        self.test_network_switch_gate.lock().await
    }

    async fn run_switch_network<F>(
        self: &Arc<Self>,
        network: Network,
        start_spv: bool,
        sender: SenderAsync<TaskResult>,
        start_backend: impl FnOnce(Arc<Self>, SenderAsync<TaskResult>) -> F,
    ) -> Result<BackendTaskSuccessResult, TaskError>
    where
        F: Future<Output = Result<(), TaskError>>,
    {
        // Closing the app cancels the token, which this process does only at
        // exit. The switch then stops between its steps instead of holding the
        // exit for the task manager's whole shutdown budget: the test hold
        // point and the wallet backend build stop at their next await, and a
        // backend that was built is torn down through the upstream shutdown,
        // never a plain drop.
        let cancellation_token = self.subtasks.cancellation_token.clone();

        #[cfg(feature = "testing")]
        tokio::select! {
            biased;
            _ = cancellation_token.cancelled() => return Err(TaskError::TaskManagerShuttingDown),
            gate = self.test_network_switch_gate.lock() => drop(gate),
        }

        // Create a new AppContext for the target network, reusing shared
        // resources (db, subtasks, connection_status) from the current context.
        // Wrapped in block_in_place because AppContext::new() does DB init
        // and file I/O which would block the async runtime.
        let data_dir = self.data_dir.clone();
        let db = self.db.clone();
        let subtasks = self.subtasks.clone();
        let connection_status = self.connection_status.clone();
        let egui_ctx = self.egui_ctx().clone();
        let app_kv = self.app_kv();
        let secret_store = self.secret_store();
        // Share the app-global role cell so the freshly-switched context
        // observes the same value (and live changes) as the rest of the
        // app — never a fresh per-context cell.
        let user_role = self.user_role_cell();
        let new_ctx = tokio::task::block_in_place(|| {
            AppContext::new(
                data_dir,
                network,
                db,
                subtasks,
                connection_status,
                egui_ctx,
                app_kv,
                secret_store,
                user_role,
            )
        })
        .map_err(|source| TaskError::NetworkContextCreationFailed {
            network,
            source: Box::new(source),
        })?;
        // Never shown: shutdown drains task results without displaying them.
        if cancellation_token.is_cancelled() {
            return Err(TaskError::TaskManagerShuttingDown);
        }
        new_ctx.install_secret_prompt(self.secret_prompt());
        // The switch runs on the frame loop of the context it leaves; the new
        // context reports to the same one, and its backend is built on it
        // below, before anyone else is handed the context.
        new_ctx.install_frame_loop(sender.clone());

        // Stops on its own when the app closes, tearing down a backend it had
        // not finished building.
        let wiring = new_ctx.ensure_wallet_backend(sender.clone()).await;
        if cancellation_token.is_cancelled() {
            if let Ok(backend) = new_ctx.wallet_backend() {
                backend.shutdown_bounded().await;
            }
            return Err(TaskError::TaskManagerShuttingDown);
        }

        let backend_wired = match wiring {
            Ok(()) => {
                // Registering the context is the frame loop's, whoever requested the switch.
                if let Err(error) = sender
                    .unfiltered()
                    .send(TaskResult::unattributed_success(
                        BackendTaskSuccessResult::NetworkContextRegistered {
                            network,
                            context: Arc::clone(&new_ctx),
                        },
                    ))
                    .await
                {
                    tracing::debug!(
                        ?network,
                        %error,
                        "Network switch context registration receiver was unavailable"
                    );
                }
                true
            }
            Err(error) => {
                tracing::warn!(
                    ?network,
                    %error,
                    "Wallet backend wiring failed after network switch"
                );
                false
            }
        };

        let mut spv_started = if start_spv && backend_wired && !cancellation_token.is_cancelled() {
            tokio::select! {
                biased;
                _ = cancellation_token.cancelled() => false,
                result = start_backend(Arc::clone(&new_ctx), sender.clone()) => {
                    match result {
                        Ok(()) => {
                            tracing::info!(?network, "SPV started after network switch");
                            true
                        }
                        Err(error) => {
                            tracing::warn!(
                                ?network,
                                %error,
                                "SPV start failed after network switch"
                            );
                            false
                        }
                    }
                }
            }
        } else {
            false
        };
        if cancellation_token.is_cancelled()
            && let Ok(backend) = new_ctx.wallet_backend()
        {
            backend.shutdown_bounded().await;
            spv_started = false;
        }
        Ok(BackendTaskSuccessResult::NetworkContextCreated {
            network,
            context: new_ctx,
            spv_started,
        })
    }

    async fn run_wallet_task(
        self: &Arc<Self>,
        task: WalletTask,
    ) -> Result<BackendTaskSuccessResult, TaskError> {
        let backend = self.wallet_backend()?;
        let result = match task {
            WalletTask::GenerateReceiveAddress { seed_hash } => {
                self.generate_receive_address(seed_hash).await
            }
            WalletTask::DeriveKeyForDisplay {
                seed_hash,
                derivation_path,
            } => {
                self.derive_key_for_display(seed_hash, derivation_path)
                    .await
            }
            WalletTask::GeneratePlatformReceiveAddress { seed_hash } => {
                self.generate_platform_receive_address(seed_hash).await
            }
            WalletTask::WarmIdentityAuthPubkeys {
                seed_hash,
                identity_index,
                key_count,
            } => {
                self.warm_identity_auth_pubkeys(seed_hash, identity_index, key_count)
                    .await
            }
            WalletTask::SignMessageWithKey {
                seed_hash,
                derivation_path,
                message,
                key_type,
            } => {
                self.sign_message_with_key(seed_hash, derivation_path, message, key_type)
                    .await
            }
            WalletTask::DeriveIdentityKeyForDisplay {
                identity_id,
                target,
                key_id,
            } => {
                self.derive_identity_key_for_display(identity_id, target, key_id)
                    .await
            }
            WalletTask::SignMessageWithIdentityKey {
                identity_id,
                target,
                key_id,
                message,
                key_type,
            } => {
                self.sign_message_with_identity_key(identity_id, target, key_id, message, key_type)
                    .await
            }
            WalletTask::ListTrackedAssetLocks { seed_hash } => backend
                .list_tracked_asset_locks(&seed_hash)
                .await
                .map(|locks| BackendTaskSuccessResult::TrackedAssetLocks { seed_hash, locks }),
            WalletTask::GetAssetLockMaxAmount {
                seed_hash,
                snapshot_generation,
                request_id,
            } => backend
                .asset_lock_max_amount(&seed_hash)
                .await
                .map(|quote| BackendTaskSuccessResult::AssetLockMaxAmount {
                    seed_hash,
                    snapshot_generation,
                    request_id,
                    amount_duffs: quote.amount_duffs,
                    observed_inputs: quote.observed_inputs,
                    is_partial: quote.is_partial,
                }),
            WalletTask::GetAssetLockFee {
                seed_hash,
                lock_amount_duffs,
                request_id,
            } => backend
                .asset_lock_fee_duffs(&seed_hash, lock_amount_duffs)
                .await
                .map(
                    |(fee_duffs, observed_inputs)| BackendTaskSuccessResult::AssetLockFee {
                        seed_hash,
                        lock_amount_duffs,
                        request_id,
                        fee_duffs,
                        observed_inputs,
                    },
                ),
            WalletTask::GetSpendLimit {
                seed_hash,
                kind,
                request_id,
            } => backend.spend_limit(&seed_hash, kind).await.map(|quote| {
                BackendTaskSuccessResult::SpendLimit {
                    seed_hash,
                    kind,
                    request_id,
                    max_credits: quote.max_credits,
                    core_fee: quote.core_fee,
                }
            }),
            WalletTask::FetchPlatformAddressBalances { seed_hash } => {
                self.fetch_platform_address_balances(seed_hash).await
            }
            WalletTask::TransferPlatformCredits {
                seed_hash,
                inputs,
                outputs,
                fee_payer_index,
            } => {
                self.transfer_platform_credits(seed_hash, inputs, outputs, fee_payer_index)
                    .await
            }
            WalletTask::FundPlatformAddressFromAssetLock {
                seed_hash,
                out_point,
                outputs,
            } => {
                self.fund_platform_address_from_asset_lock(seed_hash, out_point, outputs)
                    .await
            }
            WalletTask::WithdrawFromPlatformAddress {
                seed_hash,
                inputs,
                output_script,
                core_fee_per_byte,
                fee_payer_index,
            } => {
                self.withdraw_from_platform_address(
                    seed_hash,
                    inputs,
                    output_script,
                    core_fee_per_byte,
                    fee_payer_index,
                )
                .await
            }
            WalletTask::FundPlatformAddressFromWalletUtxos {
                seed_hash,
                amount,
                destination,
                fee_deduct_from_output,
            } => {
                self.fund_platform_address_from_wallet_utxos(
                    seed_hash,
                    amount,
                    destination,
                    fee_deduct_from_output,
                )
                .await
            }
            WalletTask::RenameHdWallet { seed_hash, alias } => {
                self.rename_hd_wallet(seed_hash, alias)
            }
            WalletTask::RenameSingleKeyWallet { address, alias } => {
                self.rename_single_key_wallet(address, alias)
            }
        };

        contextualize_wallet_backend_dapi_result(result, backend.as_ref())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::feature_gate::FeatureGate;

    /// A switch requested through the MCP server reports through a sender
    /// that passes only cache changes. The context it creates is still
    /// registered with the frame loop, and that context's frame loop and
    /// wallet backend pass every report.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_switch_through_a_filtered_sender_installs_the_frame_loop_unfiltered() {
        use crate::context::test_support::test_app_context;

        let dir = tempfile::tempdir().expect("tempdir");
        let context = test_app_context(dir.path());
        let (tx, mut rx) = tokio::sync::mpsc::channel::<TaskResult>(32);
        let filtered = SenderAsync::new(tx, context.egui_ctx().clone())
            .keeping_only(|report| matches!(report, TaskResult::CacheUpdated(_)));
        let completed = context
            .run_backend_task(
                BackendTask::SwitchNetwork {
                    network: Network::Mainnet,
                    start_spv: false,
                },
                filtered,
            )
            .await
            .expect("switch network");
        let BackendTaskSuccessResult::NetworkContextCreated {
            context: new_context,
            ..
        } = completed
        else {
            panic!("expected the created network context");
        };
        let is_registration = |report: &TaskResult| {
            matches!(report, TaskResult::Success { result, .. }
                if matches!(**result, BackendTaskSuccessResult::NetworkContextRegistered { .. }))
        };
        let mut drain = || std::iter::from_fn(|| rx.try_recv().ok()).collect::<Vec<_>>();
        assert!(drain().iter().any(is_registration));

        let registration = || {
            TaskResult::unattributed_success(BackendTaskSuccessResult::NetworkContextRegistered {
                network: Network::Mainnet,
                context: Arc::clone(&new_context),
            })
        };
        new_context
            .frame_loop_sender()
            .send(registration())
            .await
            .expect("frame loop");
        let backend = new_context.wallet_backend().expect("wired backend");
        backend
            .frame_loop_for_test()
            .send(registration())
            .await
            .expect("backend frame loop");
        assert_eq!(drain().iter().filter(|r| is_registration(r)).count(), 2);
        backend.shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn switch_network_keeps_registration_queued_after_completion() {
        use crate::context::test_support::test_app_context;

        let dir = tempfile::tempdir().expect("tempdir");
        let context = test_app_context(dir.path());
        let (tx, mut rx) = tokio::sync::mpsc::channel::<TaskResult>(32);
        let sender = SenderAsync::new(tx, context.egui_ctx().clone());
        let completed = context
            .run_backend_task(
                BackendTask::SwitchNetwork {
                    network: Network::Mainnet,
                    start_spv: false,
                },
                sender,
            )
            .await
            .expect("switch network");
        let BackendTaskSuccessResult::NetworkContextCreated {
            context: completed_context,
            spv_started,
            ..
        } = completed
        else {
            panic!("expected completed network context");
        };
        assert!(!spv_started);

        let mut registered = None;
        while let Ok(TaskResult::Success { result, .. }) = rx.try_recv() {
            if let BackendTaskSuccessResult::NetworkContextRegistered { context, .. } = *result {
                registered = Some(context);
                break;
            }
        }
        let registered = registered.expect("registration remains queued after completion");
        assert!(Arc::ptr_eq(&registered, &completed_context));
        registered
            .wallet_backend()
            .expect("registered backend")
            .shutdown()
            .await;
    }

    /// A cache notification goes to the frame loop when one listens, and is
    /// dropped without error when none does: the result of the task behind
    /// it must never be lost to the notification.
    #[tokio::test]
    async fn a_cache_notification_never_fails_the_task_behind_it() {
        let temp_dir = tempfile::tempdir().expect("temp dir");
        let context = crate::context::test_support::test_app_context(temp_dir.path());
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        let listening = SenderAsync::new(tx, context.egui_ctx().clone());
        context
            .notify_cache_changed(CacheDomain::Identities, &listening)
            .await;
        assert!(matches!(
            rx.try_recv(),
            Ok(TaskResult::CacheUpdated(CacheUpdate {
                network,
                domain: CacheDomain::Identities,
            })) if network == context.network
        ));

        let (tx, _) = tokio::sync::mpsc::channel(1);
        let unheard = SenderAsync::new(tx, context.egui_ctx().clone());
        context
            .notify_cache_changed(CacheDomain::Tokens, &unheard)
            .await;
    }

    /// A network switch installs the frame loop it runs on as the new
    /// context's, and builds the context's wallet backend on it, before the
    /// context is registered or returned: a request reaching the new context
    /// through MCP reports to the same frame loop as the GUI.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn switch_network_installs_the_frame_loop_on_the_new_context() {
        use crate::context::test_support::test_app_context;

        let temp_dir = tempfile::tempdir().expect("tempdir");
        let context = test_app_context(temp_dir.path());
        let (tx, mut rx) = tokio::sync::mpsc::channel::<TaskResult>(32);
        context.install_frame_loop(SenderAsync::new(tx, context.egui_ctx().clone()));
        let completed = context
            .run_backend_task(
                BackendTask::SwitchNetwork {
                    network: Network::Mainnet,
                    start_spv: false,
                },
                context.frame_loop_sender(),
            )
            .await
            .expect("switch network");
        let BackendTaskSuccessResult::NetworkContextCreated {
            context: new_context,
            ..
        } = completed
        else {
            panic!("expected completed network context");
        };
        while rx.try_recv().is_ok() {}

        new_context
            .frame_loop_sender()
            .send(TaskResult::Repaint)
            .await
            .expect("the new context reports to the frame loop");
        assert!(matches!(rx.try_recv(), Ok(TaskResult::Repaint)));
        let backend = new_context.wallet_backend().expect("wired backend");
        backend
            .frame_loop_for_test()
            .send(TaskResult::Repaint)
            .await
            .expect("the backend reports to the frame loop");
        assert!(matches!(rx.try_recv(), Ok(TaskResult::Repaint)));
        backend.shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn switch_network_registers_wired_backend_before_cancellation_teardown() {
        use crate::context::test_support::test_app_context;
        use crate::wallet_backend::{RememberPolicy, SecretPlaintext, SecretScope};
        use zeroize::Zeroizing;
        let seed_7b = crate::test_support::keys::seed();

        let temp_dir = tempfile::tempdir().expect("tempdir");
        let context = test_app_context(temp_dir.path());
        let (tx, mut rx) = tokio::sync::mpsc::channel::<TaskResult>(32);
        let sender = SenderAsync::new(tx, context.egui_ctx().clone());
        let mut switch = Box::pin(context.run_switch_network(
            Network::Mainnet,
            true,
            sender,
            |_, _| std::future::pending(),
        ));

        let registered_context = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                tokio::select! {
                    result = rx.recv() => {
                        let result = result.expect("switch registration result");
                        if let TaskResult::Success { result, .. } = result
                            && let BackendTaskSuccessResult::NetworkContextRegistered {
                                context, ..
                            } = *result
                        {
                            break context;
                        }
                    }
                    _ = switch.as_mut() => {
                        panic!("switch completed before early registration");
                    }
                }
            }
        })
        .await
        .expect("wired switch context is registered before network startup");

        let backend = registered_context
            .wallet_backend()
            .expect("registered context has a wired backend");
        let secret_access = backend.secret_access();
        let scope = SecretScope::HdSeed {
            seed_hash: [0x5a; 32],
        };
        secret_access.remember_session(
            &scope,
            SecretPlaintext::HdSeed(&Zeroizing::new(seed_7b)),
            RememberPolicy::UntilAppClose,
        );
        assert!(secret_access.is_session_cached(&scope));

        context.subtasks.cancellation_token.cancel();
        let result = tokio::time::timeout(Duration::from_secs(5), switch.as_mut())
            .await
            .expect("cancelled switch task terminates")
            .expect("cancelled switch returns its context");
        let BackendTaskSuccessResult::NetworkContextCreated {
            context: completed_context,
            spv_started,
            ..
        } = result
        else {
            panic!("expected completed network context");
        };

        assert!(Arc::ptr_eq(&registered_context, &completed_context));
        assert!(!spv_started);
        assert!(
            !secret_access.is_session_cached(&scope),
            "cancellation teardown clears secrets on the registered backend"
        );
        assert_eq!(
            completed_context
                .test_wallet_backend_hooks
                .bounded_shutdowns
                .load(std::sync::atomic::Ordering::Relaxed),
            1,
            "cancellation teardown runs the bounded upstream shutdown"
        );
    }

    fn dapi_connection_refused_error() -> TaskError {
        use dash_sdk::Error as SdkError;
        use dash_sdk::dapi_client::DapiClientError;
        use dash_sdk::dapi_client::transport::TransportError;

        let status = dash_sdk::dapi_grpc::tonic::Status::from_error(Box::new(
            dash_sdk::dapi_grpc::tonic::ConnectError(Box::new(std::io::Error::from(
                std::io::ErrorKind::ConnectionRefused,
            ))),
        ));
        TaskError::from(SdkError::DapiClientError(DapiClientError::Transport(
            TransportError::Grpc(status),
        )))
    }

    #[test]
    fn dapi_context_uses_the_task_sdk_generation() {
        use dash_sdk::dapi_client::{Address, AddressList};

        let exhausted_address: Address = "http://127.0.0.1:3000".parse().expect("address");
        let mut task_addresses = AddressList::new();
        task_addresses.add(exhausted_address.clone());
        assert!(task_addresses.ban(&exhausted_address));

        let mut replacement_addresses = AddressList::new();
        replacement_addresses.add("http://127.0.0.1:3001".parse().expect("address"));
        let replacement_result: Result<BackendTaskSuccessResult, TaskError> =
            contextualize_dapi_result(Err(dapi_connection_refused_error()), || {
                DapiAddressAvailability {
                    configured_total: replacement_addresses.len(),
                    live_count: replacement_addresses.get_live_addresses().len(),
                }
            });
        assert!(matches!(
            replacement_result,
            Err(TaskError::DapiConnectionRefused { .. })
        ));

        let result: Result<BackendTaskSuccessResult, TaskError> =
            contextualize_dapi_result(Err(dapi_connection_refused_error()), || {
                DapiAddressAvailability {
                    configured_total: task_addresses.len(),
                    live_count: task_addresses.get_live_addresses().len(),
                }
            });

        assert!(matches!(
            result,
            Err(TaskError::DapiAllAddressesExhausted { .. })
        ));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn wallet_dapi_context_uses_the_wired_backend_sdk_after_app_sdk_swap() {
        use crate::context::test_support::test_app_context;
        use crate::utils::egui_mpsc::SenderAsync;

        let wallet_tmp = tempfile::tempdir().expect("wallet tempdir");
        let ctx = test_app_context(wallet_tmp.path());
        let wallet_sdk = ctx.sdk.load_full();
        let wallet_addresses = wallet_sdk.address_list();
        let addresses = wallet_addresses.get_live_addresses();
        assert!(!addresses.is_empty(), "wallet SDK must have DAPI addresses");
        for address in addresses {
            assert!(wallet_addresses.ban(&address));
        }

        let (tx, _rx) = tokio::sync::mpsc::channel::<TaskResult>(32);
        let sender = SenderAsync::new(tx, ctx.egui_ctx().clone());
        ctx.ensure_wallet_backend(sender)
            .await
            .expect("wire wallet backend");

        let replacement_tmp = tempfile::tempdir().expect("replacement tempdir");
        let replacement_ctx = test_app_context(replacement_tmp.path());
        let replacement_sdk = replacement_ctx.sdk.load_full();
        assert!(
            !replacement_sdk
                .address_list()
                .get_live_addresses()
                .is_empty(),
            "replacement SDK must have a live DAPI address"
        );
        ctx.sdk.store(replacement_sdk);

        let backend = ctx.wallet_backend().expect("wired wallet backend");
        let result = contextualize_wallet_backend_dapi_result(
            Err(dapi_connection_refused_error()),
            backend.as_ref(),
        );

        assert!(matches!(
            result,
            Err(TaskError::DapiAllAddressesExhausted { .. })
        ));

        backend.shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn switch_network_propagates_secret_prompt_before_wallet_backend_wiring() {
        use crate::context::test_support::test_app_context;
        use crate::model::qualified_identity::PrivateKeyTarget;
        use crate::wallet_backend::secret_prompt::SecretScope;
        use crate::wallet_backend::secret_prompt::test_support::{ScriptedAnswer, TestPrompt};
        use crate::wallet_backend::{IdentityKeyView, SecretPrompt};
        use platform_wallet_storage::secrets::SecretString;

        let tmp = tempfile::tempdir().expect("tempdir");
        let ctx = test_app_context(tmp.path());
        let identity_id = [0x91; 32];
        let target = PrivateKeyTarget::PrivateKeyOnMainIdentity;
        let key_id = 7;
        let key = crate::test_support::keys::secret_bytes();
        let password = "network-switch-password";
        let secret_store = ctx.secret_store();
        IdentityKeyView::new(&secret_store, identity_id)
            .store_protected(&target, key_id, &key, &SecretString::new(password))
            .expect("store protected identity key");
        let prompt = Arc::new(TestPrompt::new([ScriptedAnswer::once(password)]));
        ctx.install_secret_prompt(Arc::clone(&prompt) as Arc<dyn SecretPrompt>);

        let (tx, _rx) = tokio::sync::mpsc::channel::<TaskResult>(32);
        let sender = SenderAsync::new(tx, ctx.egui_ctx().clone());
        let result = ctx
            .run_backend_task(
                BackendTask::SwitchNetwork {
                    network: Network::Mainnet,
                    start_spv: true,
                },
                sender,
            )
            .await
            .expect("switch network");

        let BackendTaskSuccessResult::NetworkContextCreated { context, .. } = result else {
            panic!("expected a newly created network context");
        };
        let backend = context.wallet_backend().expect("switched backend wired");
        let scope = SecretScope::IdentityKey {
            identity_id,
            target,
            key_id,
        };
        let resolved = backend
            .secret_access()
            .with_secret(&scope, |plaintext| {
                Ok(plaintext.expose_identity_key().copied() == Some(key))
            })
            .await
            .expect("resolve protected key through switched backend");
        assert!(
            resolved,
            "the wired backend must resolve through the source interactive prompt"
        );
        assert_eq!(
            prompt.ask_count(),
            1,
            "the switched backend must prompt once"
        );
        backend.shutdown().await;
    }

    #[test]
    fn dapi_success_skips_availability_inspection() {
        let inspected = std::cell::Cell::new(false);

        let result = contextualize_dapi_result(Ok(BackendTaskSuccessResult::None), || {
            inspected.set(true);
            DapiAddressAvailability {
                configured_total: 1,
                live_count: 0,
            }
        });

        assert!(matches!(result, Ok(BackendTaskSuccessResult::None)));
        assert!(!inspected.get());
    }

    #[test]
    fn dapi_context_maps_spawned_dpns_query_task_result() {
        let result = contextualize_dapi_task_result(
            TaskResult::unattributed_error(dapi_connection_refused_error()),
            DapiAddressAvailability {
                configured_total: 1,
                live_count: 0,
            },
        );

        assert!(matches!(
            result,
            TaskResult::Error {
                error: TaskError::DapiAllAddressesExhausted { .. },
                ..
            }
        ));
    }

    #[test]
    fn dapi_context_maps_refreshed_wallet_warning() {
        let result = contextualize_dapi_result(
            Ok(BackendTaskSuccessResult::RefreshedWallet {
                warning: Some(Arc::new(dapi_connection_refused_error())),
            }),
            || DapiAddressAvailability {
                configured_total: 1,
                live_count: 0,
            },
        );

        assert!(matches!(
            result,
            Ok(BackendTaskSuccessResult::RefreshedWallet {
                warning: Some(error)
            }) if matches!(error.as_ref(), TaskError::DapiAllAddressesExhausted { .. })
        ));
    }

    #[test]
    fn backend_task_context_preserves_document_query_and_fetch_kind() {
        use dash_sdk::dpp::data_contracts::SystemDataContract;
        use dash_sdk::dpp::system_data_contracts::load_system_data_contract;
        use dash_sdk::dpp::version::PlatformVersion;

        let contract =
            load_system_data_contract(SystemDataContract::DPNS, PlatformVersion::latest())
                .expect("DPNS contract");
        let query = DocumentQuery::new(Arc::new(contract), "domain").expect("domain query");

        let fetch =
            BackendTask::DocumentTask(Box::new(DocumentTask::FetchDocuments(query.clone())));
        let page =
            BackendTask::DocumentTask(Box::new(DocumentTask::FetchDocumentsPage(query.clone())));

        assert_eq!(
            BackendTaskContext::from(&fetch),
            BackendTaskContext::FetchDocuments(Box::new(query.clone()))
        );
        assert_eq!(
            BackendTaskContext::from(&page),
            BackendTaskContext::FetchDocumentsPage(Box::new(query))
        );
    }

    #[test]
    fn backend_task_context_preserves_reward_estimate_pair() {
        let identity_token_id = IdentityTokenIdentifier {
            identity_id: Identifier::from([1; 32]),
            token_id: Identifier::from([2; 32]),
        };
        let task = BackendTask::TokenTask(Box::new(
            TokenTask::EstimatePerpetualTokenRewardsWithExplanation {
                identity_id: identity_token_id.identity_id,
                token_id: identity_token_id.token_id,
            },
        ));

        assert_eq!(
            BackendTaskContext::from(&task),
            BackendTaskContext::TokenRewardEstimate(identity_token_id)
        );
    }

    #[test]
    fn backend_task_context_preserves_asset_lock_request_identity() {
        let seed_hash = [0x39; 32];
        let task = BackendTask::WalletTask(WalletTask::GetAssetLockMaxAmount {
            seed_hash,
            snapshot_generation: 7,
            request_id: 42,
        });

        assert_eq!(
            BackendTaskContext::from(&task).asset_lock_max_amount_request(),
            Some((seed_hash, 7, 42))
        );
    }

    #[test]
    fn backend_task_context_preserves_spend_limit_request_identity() {
        let seed_hash = [0x3a; 32];
        let task = BackendTask::WalletTask(WalletTask::GetSpendLimit {
            seed_hash,
            kind: crate::model::spend_limit::SpendLimitKind::ShieldFromPlatform,
            request_id: 43,
        });

        assert_eq!(
            BackendTaskContext::from(&task).spend_limit_request(),
            Some((
                seed_hash,
                crate::model::spend_limit::SpendLimitKind::ShieldFromPlatform,
                43
            ))
        );
    }

    #[test]
    fn backend_task_context_identifies_network_database_clear() {
        let task = BackendTask::SystemTask(SystemTask::ClearNetworkDatabase);

        assert_eq!(
            BackendTaskContext::from(&task),
            BackendTaskContext::ClearNetworkDatabase
        );
    }

    #[test]
    fn dpns_vote_context_preserves_the_originating_network() {
        let operation_id = DpnsVoteOperationId::from_bytes([7; 16]);
        let task = BackendTask::ContestedResourceTask(
            ContestedResourceTask::ReconcileDpnsVoteOperation(operation_id, Network::Mainnet),
        );

        assert_eq!(
            BackendTaskContext::from(&task),
            BackendTaskContext::DpnsVoteOperation {
                network: Network::Mainnet,
                operation_id,
            }
        );
    }

    /// Both shapes of payment broadcast must carry the network they were
    /// dispatched on: it is the only way a late "outcome unknown" error can be
    /// told apart from one belonging to the network the user has since left.
    #[test]
    fn payment_broadcast_context_carries_the_dispatch_network() {
        use crate::backend_task::core::{PaymentRecipient, WalletPaymentRequest};
        use crate::model::wallet::Wallet;
        use std::sync::RwLock;
        let seed_7 = crate::test_support::keys::seed();

        let request = WalletPaymentRequest {
            recipients: vec![PaymentRecipient {
                address: "yMLhEsf1bbDqM5p9LyrPHgM7g4Pvqp1Fbb".to_string(),
                amount_duffs: 10_000,
            }],
            override_fee: None,
        };
        let wallet = Wallet::new_from_seed(seed_7, Network::Testnet, None, None).expect("wallet");
        let direct = BackendTask::CoreTask(CoreTask::SendWalletPayment {
            wallet: Arc::new(RwLock::new(wallet)),
            request,
        });
        let contact = BackendTask::DashPayTask(Box::new(DashPayTask::SendPaymentToContact {
            identity: qualified_identity(3),
            contact_id: Identifier::from([4; 32]),
            amount_duffs: 10_000,
            memo: None,
        }));

        for task in [direct, contact] {
            let context = BackendTaskContext::for_task_on(&task, Network::Testnet);
            assert_eq!(
                context.payment_broadcast_network(),
                Some(Network::Testnet),
                "a payment broadcast must record the network it runs on: {context:?}"
            );
        }

        let unrelated = BackendTask::SystemTask(SystemTask::ClearNetworkDatabase);
        assert_eq!(
            BackendTaskContext::for_task_on(&unrelated, Network::Testnet),
            BackendTaskContext::ClearNetworkDatabase,
            "every other task keeps the context it always had"
        );
        assert_eq!(
            BackendTaskContext::for_task_on(&unrelated, Network::Testnet)
                .payment_broadcast_network(),
            None,
        );
    }

    #[test]
    fn dispatch_id_names_one_dispatch_through_its_network_binding() {
        let check = BackendTask::IdentityTask(IdentityTask::CheckLegacyRecovery {
            identity_id: Identifier::from([5; 32]),
        });
        let first = BackendTaskContext::for_dispatch(&check);
        let second = BackendTaskContext::for_dispatch(&check);
        assert!(first.dispatch_id().is_some());
        assert_ne!(first.dispatch_id(), second.dispatch_id());

        let bound = BackendTaskContext::for_dispatch_on(&check, Network::Testnet);
        assert!(bound.dispatch_id().is_some());
        let wrapped = BackendTaskContext::LegacyRecoveryOnNetwork {
            network: Network::Testnet,
            operation: Box::new(first.clone()),
        };
        assert_eq!(wrapped.dispatch_id(), first.dispatch_id());

        assert_eq!(BackendTaskContext::from(&check).dispatch_id(), None);
        assert_eq!(
            BackendTaskContext::for_task_on(&check, Network::Testnet).dispatch_id(),
            None
        );
        assert_eq!(BackendTaskContext::Unknown.dispatch_id(), None);
    }

    /// A report a request sends mid-task names the request without taking
    /// its place: it has no dispatch id, matches no request's operation, and
    /// names the network it runs on.
    #[test]
    fn an_interim_report_names_its_request_without_its_dispatch_id() {
        let refresh = BackendTaskContext::for_dispatch(&BackendTask::ContestedResourceTask(
            ContestedResourceTask::QueryDPNSContests,
        ));
        let interim = BackendTaskContext::interim(Network::Testnet, refresh.clone());

        assert_eq!(interim.dispatch_id(), None);
        assert_eq!(interim.interim_request(), Some(&refresh));
        assert_eq!(interim.undispatched_network(), Some(Network::Testnet));
        assert!(refresh.is_dpns_contest_refresh());
        assert!(
            !interim.is_dpns_contest_refresh(),
            "the report matches no request's context"
        );
        assert_eq!(refresh.interim_request(), None);
    }

    /// `is_wallet_touching` covers every task family that funnels
    /// through `WalletBackend` — the gate in `run_backend_task` relies
    /// on it to short-circuit while the cold-start migration is
    /// in-flight. Locking the matrix here prevents the gate from
    /// silently letting a future task family race the mirror.
    #[test]
    fn wallet_touching_matrix_is_stable() {
        use crate::backend_task::core::CoreTask;
        use crate::backend_task::wallet::WalletTask;
        use dash_sdk::dpp::dashcore::Network;

        let seed_hash = crate::model::wallet::WalletSeedHash::default();

        // Wallet-touching families short-circuit on a running migration.
        assert!(is_wallet_touching(&BackendTask::WalletTask(
            WalletTask::GenerateReceiveAddress { seed_hash },
        )));
        assert!(is_wallet_touching(&BackendTask::CoreTask(
            CoreTask::GetBestChainLocks,
        )));
        assert!(is_wallet_touching(&BackendTask::ShieldedTask(
            shielded::ShieldedTask::ShieldFromBalance {
                seed_hash,
                amount: 1,
            },
        )));
        assert!(is_wallet_touching(&BackendTask::IdentityTask(
            identity::IdentityTask::RefreshLoadedIdentitiesOwnedDPNSNames,
        )));
        assert!(is_wallet_touching(&BackendTask::DashPayTask(Box::new(
            dashpay::DashPayTask::SearchProfiles {
                search_query: String::new(),
            },
        ))));

        // The migration task itself must NOT be gated — that is the
        // work that flips the gate back off.
        assert!(!is_wallet_touching(&BackendTask::MigrationTask(
            MigrationTask::FinishUnwire,
        )));

        // Read-only / network-level tasks are exempt.
        assert!(!is_wallet_touching(&BackendTask::ReinitCoreClientAndSdk));
        assert!(!is_wallet_touching(&BackendTask::SwitchNetwork {
            network: Network::Testnet,
            start_spv: false,
        }));
        assert!(!is_wallet_touching(&BackendTask::DiscoverDapiNodes {
            network: Network::Testnet,
        }));
    }

    /// Regression: a load short-circuited by one of the gates above never reaches
    /// `load_identity`, so it never takes the claim that reports its outcome. The
    /// dispatching screen has already recorded it `Submitted` — without the
    /// backstop that record would stay outstanding for the rest of the session, and
    /// the Masternodes "Load" gate stuck on "Loading…" for that node.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_submitted_load_recovers_when_its_task_never_starts() {
        use crate::backend_task::identity::{IdentityInputToLoad, IdentityLoadMode};
        use crate::context::identity_load_registry::IdentityLoadPhase;
        use crate::context::migration_status::{MigrationState, MigrationStep};
        use crate::context::test_support::test_app_context;
        use crate::model::qualified_identity::IdentityType;
        use crate::model::secret::Secret;
        use dash_sdk::dpp::platform_value::string_encoding::Encoding;

        let tmp = tempfile::tempdir().expect("tempdir");
        let ctx = test_app_context(tmp.path());
        let (tx, _rx) = tokio::sync::mpsc::channel::<TaskResult>(32);
        let sender = SenderAsync::new(tx, ctx.egui_ctx().clone());

        let identity_id = Identifier::from([0x7c; 32]);
        let token = ctx
            .mark_identity_load_submitted(identity_id)
            .expect("submitted");

        ctx.migration_status().set_state(MigrationState::Running {
            step: MigrationStep::Identities,
        });

        let input = IdentityInputToLoad {
            identity_id_input: identity_id.to_string(Encoding::Hex),
            identity_type: IdentityType::Masternode,
            alias_input: String::new(),
            voting_private_key_input: Secret::new(""),
            owner_private_key_input: Secret::new(""),
            payout_address_private_key_input: Secret::new(""),
            keys_input: vec![],
            derive_keys_from_wallets: false,
            selected_wallet_seed_hash: None,
            encryption_password: None,
            load_mode: IdentityLoadMode::RejectIfExists,
            load_token: Some(token),
        };

        let result = ctx
            .run_backend_task(
                BackendTask::IdentityTask(IdentityTask::LoadIdentity(input)),
                sender,
            )
            .await;
        assert!(
            matches!(result, Err(TaskError::WalletStorageNotReady)),
            "the migration gate short-circuits a wallet-touching task, got {result:?}"
        );
        assert_eq!(
            ctx.identity_load_phase(&identity_id, token),
            Some(IdentityLoadPhase::Failed),
            "a load short-circuited before its task ran reports Failed, offering the user a retry"
        );

        if let Ok(backend) = ctx.wallet_backend() {
            backend.shutdown().await;
        }
    }

    /// A shared MCP request dispatches through `run_backend_task`, so a wallet
    /// task must remain gated while migration is paused for a desktop password.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn wallet_task_is_rejected_while_migration_awaits_password() {
        use crate::backend_task::wallet::WalletTask;
        use crate::context::migration_status::MigrationState;
        use crate::context::test_support::test_app_context;

        let tmp = tempfile::tempdir().expect("tempdir");
        let ctx = test_app_context(tmp.path());
        let (tx, _rx) = tokio::sync::mpsc::channel::<TaskResult>(32);
        let sender = SenderAsync::new(tx, ctx.egui_ctx().clone());
        let seed_hash = [0x5a; 32];

        ctx.migration_status()
            .set_state(MigrationState::AwaitingWalletPasswords {
                wallets: vec![seed_hash],
            });

        let result = ctx
            .run_backend_task(
                BackendTask::WalletTask(WalletTask::GenerateReceiveAddress { seed_hash }),
                sender,
            )
            .await;
        assert!(
            matches!(result, Err(TaskError::WalletStorageNotReady)),
            "an MCP-style wallet dispatch must stay gated during password collection, got {result:?}",
        );

        if let Ok(backend) = ctx.wallet_backend() {
            backend.shutdown().await;
        }
    }

    /// The shielded pre-check runs before the migration gate, so a role-gated
    /// shielded write reports the interface mode needed to unlock it even while a
    /// storage update collects wallet passwords.
    ///
    /// The migration gate for shielded still applies once shielded operations
    /// ship (the pre-check passes, then the gate short-circuits); its
    /// `is_wallet_touching` membership is pinned by
    /// [`wallet_touching_matrix_is_stable`]. Sibling of
    /// [`wallet_task_is_rejected_while_migration_awaits_password`], which pins the
    /// migration gate for a task with no pre-check.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn unavailable_shielded_write_is_refused_before_the_migration_gate() {
        use crate::backend_task::shielded::ShieldedTask;
        use crate::context::migration_status::MigrationState;
        use crate::context::test_support::test_app_context;
        use crate::sdk_wrapper::MIN_PLATFORM_VERSION;

        let tmp = tempfile::tempdir().expect("tempdir");
        let ctx = test_app_context(tmp.path());
        crate::context::test_support::prove_protocol_version(
            &ctx,
            MIN_PLATFORM_VERSION.protocol_version,
        );
        assert!(!FeatureGate::ShieldedOperations.is_available(&ctx));
        let (tx, _rx) = tokio::sync::mpsc::channel::<TaskResult>(32);
        let sender = SenderAsync::new(tx, ctx.egui_ctx().clone());
        let seed_hash = [0x5a; 32];

        ctx.migration_status()
            .set_state(MigrationState::AwaitingWalletPasswords {
                wallets: vec![seed_hash],
            });

        let result = ctx
            .run_backend_task(
                BackendTask::ShieldedTask(ShieldedTask::ShieldFromBalance {
                    seed_hash,
                    amount: 100_000,
                }),
                sender,
            )
            .await;
        assert!(
            matches!(result, Err(TaskError::ShieldedOperationsRoleUnavailable)),
            "the shielded pre-check must report the role gate before the migration gate, got {result:?}",
        );

        if let Ok(backend) = ctx.wallet_backend() {
            backend.shutdown().await;
        }
    }

    /// Every task paid from an identity's credits names that identity, so
    /// its stored balance is read back after the task; reads name nobody.
    #[test]
    fn paid_tasks_name_the_identity_that_pays_for_them() {
        use crate::backend_task::tokens::TokenContractParams;
        use crate::model::dashpay::{ContactInfoUpdate, ContactQr, UnreadableContactInfoPolicy};
        use crate::model::qualified_contract::QualifiedContract;
        use crate::ui::tokens::tokens_screen::IdentityTokenInfo;
        use dash_sdk::dpp::data_contract::TokenConfiguration;
        use dash_sdk::dpp::data_contract::accessors::v0::DataContractV0Getters;
        use dash_sdk::dpp::data_contract::associated_token::token_configuration::v0::TokenConfigurationV0;
        use dash_sdk::dpp::data_contract::associated_token::token_configuration_item::TokenConfigurationChangeItem;
        use dash_sdk::dpp::data_contract::associated_token::token_distribution_key::TokenDistributionType;
        use dash_sdk::dpp::data_contract::change_control_rules::authorized_action_takers::AuthorizedActionTakers;
        use dash_sdk::dpp::data_contracts::SystemDataContract;
        use dash_sdk::dpp::document::DocumentV0;
        use dash_sdk::dpp::system_data_contracts::load_system_data_contract;
        use dash_sdk::dpp::version::PlatformVersion;
        use dash_sdk::platform::IdentityPublicKey;

        // Every other identity-typed field holds a different identity, so a
        // payer read from the wrong field fails the comparison.
        let payer = qualified_identity(0x21);
        let payer_id = payer.identity.id();
        let bystander = qualified_identity(0x22);
        let other = Identifier::from([0x31; 32]);
        let contract = Arc::new(
            load_system_data_contract(SystemDataContract::DPNS, PlatformVersion::latest())
                .expect("DPNS contract"),
        );
        let document_type = contract
            .document_type_cloned_for_name("domain")
            .expect("domain type");
        let document = Document::V0(DocumentV0::default());
        let key = IdentityPublicKey::random_key(1, Some(1), PlatformVersion::latest());
        let config = TokenConfigurationV0::default_most_restrictive();
        let rules = config.manual_minting_rules.clone();
        let params = TokenContractParams {
            token_names: Vec::new(),
            contract_keywords: Vec::new(),
            token_description: None,
            should_capitalize: false,
            decimals: 0,
            base_supply: 0,
            max_supply: None,
            start_paused: false,
            allow_transfers_to_frozen_identities: false,
            keeps_history: config.keeps_history,
            main_control_group: None,
            manual_minting_rules: rules.clone(),
            manual_burning_rules: rules.clone(),
            freeze_rules: rules.clone(),
            unfreeze_rules: rules.clone(),
            destroy_frozen_funds_rules: rules.clone(),
            emergency_action_rules: rules.clone(),
            max_supply_change_rules: rules.clone(),
            conventions_change_rules: rules.clone(),
            main_control_group_change_authorized: AuthorizedActionTakers::NoOne,
            distribution_rules: config.distribution_rules.clone(),
            groups: BTreeMap::new(),
            document_schemas: None,
            marketplace_rules: rules,
            transferable: true,
        };
        let token = |task: TokenTask| BackendTask::TokenTask(Box::new(task));
        let contract_task = |task: ContractTask| BackendTask::ContractTask(Box::new(task));
        let document_task = |task: DocumentTask| BackendTask::DocumentTask(Box::new(task));
        let dashpay = |task: DashPayTask| BackendTask::DashPayTask(Box::new(task));

        let paid = [
            token(TokenTask::RegisterTokenContract {
                identity: payer.clone(),
                signing_key: Box::new(key.clone()),
                params: Box::new(params),
            }),
            token(TokenTask::MintTokens {
                sending_identity: payer.clone(),
                data_contract: contract.clone(),
                token_position: 0,
                signing_key: key.clone(),
                public_note: None,
                amount: 1,
                recipient_id: Some(other),
                group_info: None,
            }),
            token(TokenTask::TransferTokens {
                sending_identity: payer.clone(),
                recipient_id: other,
                amount: 1,
                data_contract: contract.clone(),
                token_position: 0,
                signing_key: key.clone(),
                public_note: None,
            }),
            token(TokenTask::BurnTokens {
                owner_identity: payer.clone(),
                data_contract: contract.clone(),
                token_position: 0,
                signing_key: key.clone(),
                public_note: None,
                amount: 1,
                group_info: None,
            }),
            token(TokenTask::DestroyFrozenFunds {
                actor_identity: payer.clone(),
                data_contract: contract.clone(),
                token_position: 0,
                signing_key: key.clone(),
                public_note: None,
                frozen_identity: other,
                group_info: None,
            }),
            token(TokenTask::FreezeTokens {
                actor_identity: payer.clone(),
                data_contract: contract.clone(),
                token_position: 0,
                signing_key: key.clone(),
                public_note: None,
                freeze_identity: other,
                group_info: None,
            }),
            token(TokenTask::UnfreezeTokens {
                actor_identity: payer.clone(),
                data_contract: contract.clone(),
                token_position: 0,
                signing_key: key.clone(),
                public_note: None,
                unfreeze_identity: other,
                group_info: None,
            }),
            token(TokenTask::PauseTokens {
                actor_identity: payer.clone(),
                data_contract: contract.clone(),
                token_position: 0,
                signing_key: key.clone(),
                public_note: None,
                group_info: None,
            }),
            token(TokenTask::ResumeTokens {
                actor_identity: payer.clone(),
                data_contract: contract.clone(),
                token_position: 0,
                signing_key: key.clone(),
                public_note: None,
                group_info: None,
            }),
            token(TokenTask::ClaimTokens {
                data_contract: contract.clone(),
                token_position: 0,
                actor_identity: payer.clone(),
                distribution_type: TokenDistributionType::OncePerIdentity,
                signing_key: key.clone(),
                public_note: None,
            }),
            token(TokenTask::UpdateTokenConfig {
                identity_token_info: Box::new(IdentityTokenInfo {
                    token_id: other,
                    token_alias: String::new(),
                    identity: payer.clone(),
                    data_contract: QualifiedContract {
                        contract: contract.as_ref().clone(),
                        alias: None,
                    },
                    token_config: TokenConfiguration::V0(config.clone()),
                    token_position: 0,
                }),
                change_item: TokenConfigurationChangeItem::TokenConfigurationNoChange,
                signing_key: key.clone(),
                public_note: None,
                group_info: None,
            }),
            token(TokenTask::PurchaseTokens {
                identity: payer.clone(),
                data_contract: contract.clone(),
                token_position: 0,
                signing_key: key.clone(),
                amount: 1,
                total_agreed_price: 1,
            }),
            token(TokenTask::SetDirectPurchasePrice {
                identity: payer.clone(),
                data_contract: contract.clone(),
                token_position: 0,
                signing_key: key.clone(),
                token_pricing_schedule: None,
                public_note: None,
                group_info: None,
            }),
            contract_task(ContractTask::RegisterDataContract(
                contract.as_ref().clone(),
                String::new(),
                payer.clone(),
                key.clone(),
            )),
            contract_task(ContractTask::UpdateDataContract(
                contract.as_ref().clone(),
                payer.clone(),
                key.clone(),
            )),
            document_task(DocumentTask::BroadcastDocument {
                document: document.clone(),
                token_payment_info: None,
                action_fee_agreement: None,
                entropy: [0; 32],
                document_type: document_type.clone(),
                data_contract: contract.clone(),
                qualified_identity: payer.clone(),
                identity_key: key.clone(),
            }),
            document_task(DocumentTask::DeleteDocument {
                document_id: other,
                action_fee_agreement: None,
                document_type: document_type.clone(),
                data_contract: contract.clone(),
                qualified_identity: payer.clone(),
                identity_key: key.clone(),
                token_payment_info: None,
            }),
            document_task(DocumentTask::DeleteIndexOnlyDocument {
                entry_owner_id: payer_id,
                document_id: other,
                values: Default::default(),
                action_fee_agreement: None,
                document_type: document_type.clone(),
                data_contract: contract.clone(),
                qualified_identity: payer.clone(),
                identity_key: key.clone(),
                token_payment_info: None,
            }),
            document_task(DocumentTask::ReplaceDocument {
                document,
                action_fee_agreement: None,
                document_type: document_type.clone(),
                data_contract: contract.clone(),
                qualified_identity: payer.clone(),
                identity_key: key.clone(),
                token_payment_info: None,
            }),
            document_task(DocumentTask::TransferDocument {
                document_id: other,
                action_fee_agreement: None,
                new_owner_id: bystander.identity.id(),
                document_type: document_type.clone(),
                data_contract: contract.clone(),
                qualified_identity: payer.clone(),
                identity_key: key.clone(),
                token_payment_info: None,
            }),
            document_task(DocumentTask::PurchaseDocument {
                price: 1,
                action_fee_agreement: None,
                document_id: other,
                document_type: document_type.clone(),
                data_contract: contract.clone(),
                qualified_identity: payer.clone(),
                identity_key: key.clone(),
                token_payment_info: None,
            }),
            document_task(DocumentTask::SetDocumentPrice {
                price: 1,
                action_fee_agreement: None,
                document_id: other,
                document_type,
                data_contract: contract.clone(),
                qualified_identity: payer.clone(),
                identity_key: key.clone(),
                token_payment_info: None,
            }),
            dashpay(DashPayTask::UpdateProfile {
                identity: payer.clone(),
                display_name: Some("QA".to_string()),
                bio: None,
                avatar_url: None,
            }),
            dashpay(DashPayTask::SendContactRequest {
                identity: payer.clone(),
                signing_key: key.clone(),
                to_username: "bob.dash".to_string(),
                account_label: None,
            }),
            dashpay(DashPayTask::SendContactRequestWithProof {
                identity: payer.clone(),
                signing_key: key.clone(),
                qr: {
                    use platform_wallet::wallet::identity::crypto::auto_accept::{
                        encode_auto_accept_key_blob, encode_dashpay_contact_uri,
                    };
                    let key = dash_sdk::dpp::dashcore::ecdsa::EcdsaSecretKey::from_bytes(
                        &crate::test_support::keys::secret_bytes(),
                    )
                    .expect("valid test key");
                    let uri = encode_dashpay_contact_uri(
                        "bob",
                        &encode_auto_accept_key_blob(&key, u32::MAX),
                    );
                    ContactQr::parse(&uri, 0).expect("a contact QR code")
                },
            }),
            dashpay(DashPayTask::AcceptContactRequest {
                identity: payer.clone(),
                request_id: other,
            }),
            dashpay(DashPayTask::RejectContactRequest {
                identity: payer.clone(),
                request_id: other,
                unreadable: UnreadableContactInfoPolicy::Abort,
            }),
            dashpay(DashPayTask::CancelContactRequest {
                identity: payer.clone(),
                request_id: other,
                unreadable: UnreadableContactInfoPolicy::Abort,
            }),
            dashpay(DashPayTask::UpdateContactInfo {
                identity: payer.clone(),
                contact_id: other,
                update: ContactInfoUpdate::visibility(true),
            }),
        ];
        for (index, task) in paid.iter().enumerate() {
            assert_eq!(task.fee_payer(), Some(payer_id), "paid task #{index}");
        }

        let free = [
            token(TokenTask::QueryMyTokenBalances),
            token(TokenTask::TrackTokenBalancesAgain(vec![
                crate::model::token::IdentityTokenIdentifier {
                    identity_id: payer_id,
                    token_id: other,
                },
            ])),
            contract_task(ContractTask::FetchContracts(vec![contract.id()])),
            contract_task(ContractTask::FetchContractFeePots(contract.id())),
            // Fee claims already persist the balances proved by the payout.
            contract_task(ContractTask::ClaimContractFees {
                contract_id: contract.id(),
                pot:
                    dash_sdk::dpp::data_contract::document_type::action_fees::ContractFeePot::Owner,
                identity: Box::new(payer.clone()),
            }),
            contract_task(ContractTask::FetchActiveGroupActions(
                QualifiedContract {
                    contract: contract.as_ref().clone(),
                    alias: None,
                },
                payer.clone(),
            )),
            dashpay(DashPayTask::LoadProfile {
                identity: payer.clone(),
            }),
            dashpay(DashPayTask::SendPaymentToContact {
                identity: payer.clone(),
                contact_id: other,
                amount_duffs: 1,
                memo: None,
            }),
            BackendTask::IdentityTask(IdentityTask::RefreshIdentity(payer)),
            BackendTask::SystemTask(SystemTask::ClearNetworkDatabase),
        ];
        for (index, task) in free.iter().enumerate() {
            assert_eq!(task.fee_payer(), None, "free task #{index}");
        }
    }

    /// Regression: after a paid task the Identity hub kept showing the
    /// pre-fee balance. A paid task run through `run_backend_task` stores the
    /// payer's balance read back afterwards, and announces it. The read runs
    /// after the result is returned and the task's claim is released, so a
    /// slow balance read delays neither. Accepting an already answered
    /// contact request succeeds without a broadcast, so a mock SDK can drive it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_paid_task_run_through_dispatch_stores_the_payers_new_balance() {
        use dash_sdk::dpp::document::DocumentV0;
        use dash_sdk::dpp::identity::accessors::IdentitySettersV0;
        use dash_sdk::dpp::platform_value::Value;
        use dash_sdk::drive::query::{WhereClause, WhereOperator};
        use dash_sdk::query_types::IdentityBalance;

        let dir = tempfile::tempdir().expect("tempdir");
        let context = crate::context::test_support::test_app_context(dir.path());
        let (tx, mut rx) = tokio::sync::mpsc::channel::<TaskResult>(32);
        let sender = SenderAsync::new(tx, context.egui_ctx().clone());
        context
            .ensure_wallet_backend(sender.clone())
            .await
            .expect("wire wallet backend");

        // The mock reports the latest protocol version, and the system
        // contracts the queries carry follow it; start the SDK at that version
        // and prove it before building them.
        let sdk = crate::context::test_support::mock_sdk_at_for(
            &context,
            dash_sdk::dpp::version::LATEST_VERSION,
        );
        let mut mock = sdk.clone();
        context.sdk.store(Arc::new(sdk));
        crate::context::test_support::prove_protocol_version(
            &context,
            dash_sdk::dpp::version::LATEST_VERSION,
        );

        let mut payer = qualified_identity(0x21);
        payer.identity.set_balance(43_600_388_314);
        context
            .update_local_qualified_identity(&payer)
            .expect("store payer");
        let payer_id = payer.identity.id();
        let requester = Identifier::from([0x22; 32]);
        let request_id = Identifier::from([0x23; 32]);
        let request_document = |id: Identifier, owner: Identifier, to: Identifier| {
            let mut document = DocumentV0 {
                id,
                owner_id: owner,
                ..Default::default()
            };
            document
                .properties
                .insert("toUserId".to_string(), Value::Identifier(to.to_buffer()));
            Document::V0(document)
        };
        let contact_requests = || {
            DocumentQuery::new(context.dashpay_contract(), "contactRequest")
                .expect("contactRequest query")
        };
        let mut answered = contact_requests()
            .with_where(WhereClause {
                field: "$ownerId".to_string(),
                operator: WhereOperator::Equal,
                value: Value::Identifier(payer_id.to_buffer()),
            })
            .with_where(WhereClause {
                field: "toUserId".to_string(),
                operator: WhereOperator::Equal,
                value: Value::Identifier(requester.to_buffer()),
            });
        answered.limit = 1;
        let reply_id = Identifier::from([0x24; 32]);
        let reply: Documents = [(
            reply_id,
            Some(request_document(reply_id, payer_id, requester)),
        )]
        .into_iter()
        .collect();

        mock.mock()
            .expect_fetch(
                DocumentQuery::with_document_id(contact_requests(), &request_id),
                Some(request_document(request_id, requester, payer_id)),
            )
            .await
            .expect("incoming request expectation");
        mock.mock()
            .expect_fetch_many::<Identifier, Document, _, Documents>(answered, Some(reply))
            .await
            .expect("existing reply expectation");
        mock.mock()
            .expect_fetch::<IdentityBalance, _>(payer_id, Some(3_400_000_000))
            .await
            .expect("balance expectation");

        // Holding the gate keeps the balance read from starting: a read
        // slower than anything the task itself waits for.
        let slow_read = context.test_fee_payer_refresh_gate.lock().await;
        let result = context
            .run_backend_task(
                BackendTask::DashPayTask(Box::new(DashPayTask::AcceptContactRequest {
                    identity: payer,
                    request_id,
                })),
                sender,
            )
            .await;

        assert!(
            matches!(
                result,
                Ok(BackendTaskSuccessResult::DashPayContactAlreadyEstablished { .. })
            ),
            "{result:?}"
        );
        let stored_balance = || {
            context
                .get_local_qualified_identity(&payer_id)
                .expect("read payer")
                .expect("payer stored")
                .identity
                .balance()
        };
        assert_eq!(
            stored_balance(),
            43_600_388_314,
            "read ran before the result"
        );
        assert!(
            context
                .try_claim_contact_request_action(request_id)
                .is_some(),
            "the request's claim is released before the balance is read"
        );

        drop(slow_read);
        let announced = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                match rx.recv().await {
                    Some(TaskResult::CacheUpdated(update)) => break update,
                    Some(_) => continue,
                    None => panic!("channel closed before the balance was announced"),
                }
            }
        })
        .await
        .expect("balance refresh announced");
        assert_eq!(
            announced,
            CacheUpdate {
                network: context.network,
                domain: CacheDomain::Identities,
            }
        );
        assert_eq!(stored_balance(), 3_400_000_000);
    }

    /// A failed paid task reads no balance back: nothing was necessarily paid.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_failed_paid_task_reads_no_balance_back() {
        let dir = tempfile::tempdir().expect("tempdir");
        let context = crate::context::test_support::test_app_context(dir.path());
        let (tx, _rx) = tokio::sync::mpsc::channel::<TaskResult>(32);
        let sender = SenderAsync::new(tx, context.egui_ctx().clone());
        context.sdk.store(Arc::new(dash_sdk::Sdk::new_mock()));
        let payer = qualified_identity(0x21);

        // A spawned read would wait here, still active, for the test to look.
        let _gate = context.test_fee_payer_refresh_gate.lock().await;
        let result = context
            .run_backend_task(
                BackendTask::DashPayTask(Box::new(DashPayTask::AcceptContactRequest {
                    identity: payer,
                    request_id: Identifier::from([0x23; 32]),
                })),
                sender,
            )
            .await;

        assert!(result.is_err(), "{result:?}");
        assert!(!context.subtasks.is_active("fee_payer_balance_refresh"));
    }

    fn qualified_identity(byte: u8) -> crate::model::qualified_identity::QualifiedIdentity {
        use crate::model::qualified_identity::{IdentityStatus, IdentityType, QualifiedIdentity};
        use dash_sdk::dpp::dashcore::Network;
        use dash_sdk::dpp::identity::Identity;
        use dash_sdk::dpp::version::PlatformVersion;
        use std::collections::BTreeMap;

        let identity = Identity::create_basic_identity(
            Identifier::from([byte; 32]),
            PlatformVersion::latest(),
        )
        .expect("basic identity");
        QualifiedIdentity {
            identity,
            associated_voter_identity: None,
            associated_operator_identity: None,
            associated_owner_key_id: None,
            identity_type: IdentityType::User,
            alias: None,
            private_keys: Default::default(),
            dpns_names: vec![],
            associated_wallets: BTreeMap::new(),
            secret_access: None,
            wallet_index: None,
            top_ups: Default::default(),
            status: IdentityStatus::Active,
            network: Network::Testnet,
        }
    }

    /// `dashpay_request_id` names a request only for the three guarded contact
    /// actions; every other DashPay task — and every non-DashPay task — names
    /// none, so the migration gate keeps its bare variant for them.
    #[test]
    fn dashpay_request_id_extracts_only_the_three_contact_actions() {
        use crate::backend_task::dashpay::DashPayTask;
        use crate::model::dashpay::UnreadableContactInfoPolicy;

        let request_id = Identifier::from([0x11; 32]);
        let dashpay = |t: DashPayTask| BackendTask::DashPayTask(Box::new(t));

        assert_eq!(
            dashpay_request_id(&dashpay(DashPayTask::AcceptContactRequest {
                identity: qualified_identity(1),
                request_id,
            })),
            Some(request_id)
        );
        assert_eq!(
            dashpay_request_id(&dashpay(DashPayTask::RejectContactRequest {
                identity: qualified_identity(1),
                request_id,
                unreadable: UnreadableContactInfoPolicy::Abort,
            })),
            Some(request_id)
        );
        assert_eq!(
            dashpay_request_id(&dashpay(DashPayTask::CancelContactRequest {
                identity: qualified_identity(1),
                request_id,
                unreadable: UnreadableContactInfoPolicy::Abort,
            })),
            Some(request_id)
        );
        assert_eq!(
            dashpay_request_id(&dashpay(DashPayTask::SearchProfiles {
                search_query: String::new(),
            })),
            None,
            "a non-contact-action DashPay task names no request"
        );
        assert_eq!(
            dashpay_request_id(&BackendTask::ReinitCoreClientAndSdk),
            None,
            "a non-DashPay task names no request"
        );
    }

    #[test]
    fn app_context_allows_only_one_backend_execution_per_contact_request() {
        use crate::context::test_support::test_app_context;

        let tmp = tempfile::tempdir().expect("tempdir");
        let ctx = test_app_context(tmp.path());
        let request_id = Identifier::from([0x33; 32]);
        let first = ctx
            .try_claim_contact_request_action(request_id)
            .expect("first execution claims the request");

        assert!(ctx.contact_request_action_is_in_flight(&request_id));
        assert!(
            ctx.try_claim_contact_request_action(request_id).is_none(),
            "another UI surface must not start the same paid request action"
        );

        drop(first);
        assert!(!ctx.contact_request_action_is_in_flight(&request_id));
        assert!(ctx.try_claim_contact_request_action(request_id).is_some());
    }

    /// End-to-end: the migration gate wraps a rejected DashPay contact action in
    /// `DashPayContactRequestActionFailed` carrying its request ID (so the Hub
    /// un-sticks only that row), and a rejected contact details write in
    /// `DashPayContactInfoActionFailed` naming its owner and contact, while a
    /// non-contact wallet-touching task keeps the bare `WalletStorageNotReady`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn gate_rejection_wraps_a_contact_action_but_not_other_tasks() {
        use crate::backend_task::dashpay::DashPayTask;
        use crate::context::migration_status::{MigrationState, MigrationStep};
        use crate::context::test_support::test_app_context;

        let tmp = tempfile::tempdir().expect("tempdir");
        let ctx = test_app_context(tmp.path());
        ctx.migration_status().set_state(MigrationState::Running {
            step: MigrationStep::Identities,
        });

        let request_id = Identifier::from([0x22; 32]);

        let (tx, _rx) = tokio::sync::mpsc::channel::<TaskResult>(32);
        let contact_result = ctx
            .run_backend_task(
                BackendTask::DashPayTask(Box::new(DashPayTask::AcceptContactRequest {
                    identity: qualified_identity(9),
                    request_id,
                })),
                SenderAsync::new(tx, ctx.egui_ctx().clone()),
            )
            .await;
        assert!(
            matches!(
                &contact_result,
                Err(TaskError::DashPayContactRequestActionFailed { request_id: r, source })
                    if *r == request_id
                        && matches!(source.as_ref(), TaskError::WalletStorageNotReady)
            ),
            "a gate-rejected contact action must name its request: {contact_result:?}"
        );

        // A contact's details write names its owner and contact, so the hub
        // releases only that write's guard.
        let contact_id = Identifier::from([0x33; 32]);
        let owner = qualified_identity(9);
        let owner_id = owner.identity.id();
        let (tx, _rx) = tokio::sync::mpsc::channel::<TaskResult>(32);
        let note_result = ctx
            .run_backend_task(
                BackendTask::DashPayTask(Box::new(DashPayTask::UpdateContactInfo {
                    identity: owner,
                    contact_id,
                    update: crate::model::dashpay::ContactInfoUpdate::note(None),
                })),
                SenderAsync::new(tx, ctx.egui_ctx().clone()),
            )
            .await;
        assert!(
            matches!(
                &note_result,
                Err(TaskError::DashPayContactInfoActionFailed { identity_id, contact_id: c, source })
                    if *identity_id == owner_id
                        && *c == contact_id
                        && matches!(source.as_ref(), TaskError::WalletStorageNotReady)
            ),
            "a gate-rejected contact details write must name its owner and contact: {note_result:?}"
        );

        let (tx, _rx) = tokio::sync::mpsc::channel::<TaskResult>(32);
        let search_result = ctx
            .run_backend_task(
                BackendTask::DashPayTask(Box::new(DashPayTask::SearchProfiles {
                    search_query: String::new(),
                })),
                SenderAsync::new(tx, ctx.egui_ctx().clone()),
            )
            .await;
        assert!(
            matches!(&search_result, Err(TaskError::WalletStorageNotReady)),
            "a non-contact wallet-touching task stays bare: {search_result:?}"
        );

        if let Ok(backend) = ctx.wallet_backend() {
            backend.shutdown().await;
        }
    }

    /// Only the storage-open variants (data from a newer/incompatible
    /// build, or an unwritable data folder) are terminal; every other init
    /// error is a transient deferral.
    #[test]
    fn terminal_storage_open_errors_are_classified() {
        assert!(is_terminal_storage_open_error(
            &TaskError::WalletDataTooNew {
                found: 99,
                max_supported: 1,
            }
        ));
        assert!(is_terminal_storage_open_error(
            &TaskError::WalletDataIncompatible {
                source: platform_wallet_storage::WalletStorageError::Io(std::io::Error::other(
                    "incompatible test fixture",
                ))
                .into(),
            }
        ));
        assert!(is_terminal_storage_open_error(
            &TaskError::WalletStorageAccessDenied {
                source: platform_wallet_storage::WalletStorageError::Io(std::io::Error::from(
                    std::io::ErrorKind::PermissionDenied,
                ))
                .into(),
            }
        ));
        // A data folder the app may not open the wallet lock or the seed
        // vault in fails the same way on every retry.
        assert!(is_terminal_storage_open_error(
            &TaskError::WalletStorageLockAccessDenied {
                source: std::io::Error::from(std::io::ErrorKind::PermissionDenied),
            }
        ));
        assert!(is_terminal_storage_open_error(
            &TaskError::SecretStoreAccessDenied {
                source: Box::new(platform_wallet_storage::secrets::SecretStoreError::Io(
                    platform_wallet_storage::secrets::IoError {
                        path: None,
                        source: std::io::Error::from(std::io::ErrorKind::PermissionDenied),
                    },
                )),
            }
        ));
        assert!(is_terminal_storage_open_error(
            &TaskError::WalletDataNeedsUpgradeRelease {
                networks: crate::backend_task::error::UpgradeReleaseNetworks(vec![
                    dash_sdk::dpp::dashcore::Network::Testnet,
                ]),
            }
        ));
        assert!(is_terminal_storage_open_error(
            &TaskError::AppDataNeedsUpgradeRelease {
                database: std::path::PathBuf::from("det-app.sqlite"),
            }
        ));
        assert!(is_terminal_storage_open_error(
            &TaskError::WalletDataCheckFailed {
                database: std::path::PathBuf::from("det-testnet.sqlite"),
                source: rusqlite::Error::InvalidQuery.into(),
            }
        ));
        // A transient pre-wire state must NOT be treated as terminal.
        assert!(!is_terminal_storage_open_error(
            &TaskError::WalletBackendNotYetWired
        ));
        assert!(!is_terminal_storage_open_error(
            &TaskError::WalletStorageNotReady
        ));
    }

    #[test]
    fn pinned_lineage_sqlite_contention_can_be_retried() {
        for code in [rusqlite::ffi::SQLITE_BUSY, rusqlite::ffi::SQLITE_LOCKED] {
            let error = TaskError::WalletDataCheckFailed {
                database: std::path::PathBuf::from("det-testnet.sqlite"),
                source: rusqlite::Error::SqliteFailure(rusqlite::ffi::Error::new(code), None)
                    .into(),
            };
            assert!(!is_terminal_storage_open_error(&error), "{error:?}");
        }
    }

    #[test]
    fn receive_address_context_retains_the_wallet_identity() {
        let seed_hash = [7; 32];
        let task = BackendTask::WalletTask(WalletTask::GenerateReceiveAddress { seed_hash });
        let context = BackendTaskContext::from(&task);

        assert_eq!(context.generated_receive_address_wallet(), Some(seed_hash));
        assert_eq!(
            BackendTaskContext::from(&BackendTask::WalletTask(
                WalletTask::ListTrackedAssetLocks { seed_hash },
            ))
            .generated_receive_address_wallet(),
            None,
        );
    }
}
