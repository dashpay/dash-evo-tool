//! Typed error envelope for backend tasks.
//!
//! `Display` → user-friendly text (shown in `MessageBanner`).
//! `Debug` → variant name + fields (logged and shown in collapsible details).

use crate::model::asset_lock::validate_asset_lock_minimum;
use crate::model::fee_estimation::{format_credits_as_dash, format_duffs_as_dash};
use crate::model::qualified_identity::IdentityType;
use crate::model::request_type::RequestType;
use crate::wallet_backend::platform_compatibility::StorageFailure;
use dash_sdk::Error as SdkError;
use dash_sdk::dapi_client::DapiClientError;
use dash_sdk::dapi_client::transport::TransportError;
use dash_sdk::dapi_grpc::tonic::{Code, ConnectError, Status, TimeoutExpired};
use dash_sdk::dashcore_rpc;
use dash_sdk::dpp::ProtocolError;
use dash_sdk::dpp::consensus::ConsensusError;
use dash_sdk::dpp::consensus::basic::basic_error::BasicError;
use dash_sdk::dpp::consensus::signature::SignatureError;
use dash_sdk::dpp::consensus::state::state_error::StateError;
use dash_sdk::dpp::dashcore;
use dash_sdk::dpp::dashcore::Network;
use dash_sdk::dpp::fee::Credits;
use dash_sdk::dpp::identity::KeyID;
use dash_sdk::dpp::platform_value::string_encoding::Encoding;
use dash_sdk::platform::Identifier;
use platform_wallet::wallet::asset_lock::tracked::TrackedAssetLock;
use std::{error::Error as _, fmt, io};
use thiserror::Error;

const DAPI_ENDPOINTS_EXHAUSTED_MESSAGE: &str = "All Dash network servers are unreachable. Wait a minute and retry. \
     If this keeps happening, open Settings and choose \"Refresh DAPI endpoints\" on Mainnet or Testnet. \
     For other networks, check your saved server addresses.";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct DapiAddressAvailability {
    pub(crate) configured_total: usize,
    pub(crate) live_count: usize,
}

impl DapiAddressAvailability {
    pub(crate) fn from_sdk(sdk: &dash_sdk::Sdk) -> Self {
        let address_list = sdk.address_list();
        Self {
            configured_total: address_list.len(),
            live_count: address_list.get_live_addresses().len(),
        }
    }

    fn all_configured_addresses_are_exhausted(self) -> bool {
        self.configured_total != 0 && self.live_count == 0
    }
}

/// The token operation a wallet-runtime token failure belongs to.
///
/// Upstream `PlatformWalletError::TokenOperationFailed` names the operation with
/// a fixed `&'static str` label (a discriminator, not a message); this is its
/// typed form, so each failure gets a complete, translatable sentence.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TokenOperationKind {
    Claim,
    Mint,
    Burn,
    Transfer,
    Freeze,
    Unfreeze,
    DestroyFrozenFunds,
    Pause,
    Resume,
    SetPrice,
    Purchase,
    ConfigUpdate,
    /// A label this build does not know (a newer upstream operation). The
    /// raw label is kept for `Debug` and logs, never shown to the user.
    Unrecognized {
        label: &'static str,
    },
}

impl TokenOperationKind {
    /// The kind for the operation label upstream puts in
    /// `PlatformWalletError::TokenOperationFailed::operation`.
    ///
    /// Upstream exposes the operation only as this `&'static str` (no typed
    /// enum), so every label it uses is matched here; an unknown one is
    /// logged at warn and kept as [`Self::Unrecognized`], never silently
    /// folded into another operation.
    pub fn from_upstream_label(label: &'static str) -> Self {
        match label {
            "claim" => Self::Claim,
            "mint" => Self::Mint,
            "burn" => Self::Burn,
            "transfer" => Self::Transfer,
            "freeze" => Self::Freeze,
            "unfreeze" => Self::Unfreeze,
            "destroy frozen funds" => Self::DestroyFrozenFunds,
            "pause" => Self::Pause,
            "resume" => Self::Resume,
            "set price" => Self::SetPrice,
            "purchase" => Self::Purchase,
            "config update" => Self::ConfigUpdate,
            label => {
                tracing::warn!(
                    label,
                    "Unrecognized upstream token operation label; showing a generic message"
                );
                Self::Unrecognized { label }
            }
        }
    }

    /// The user-facing sentence for a failure of this operation.
    fn failure_message(self) -> &'static str {
        match self {
            Self::Claim => "The token claim did not complete. Check your connection and try again.",
            Self::Mint => {
                "Minting the tokens did not complete. Check your connection and try again."
            }
            Self::Burn => {
                "Burning the tokens did not complete. Check your connection and try again."
            }
            Self::Transfer => {
                "Sending the tokens did not complete. Check your connection and try again."
            }
            Self::Freeze => {
                "Freezing the token account did not complete. Check your connection and try again."
            }
            Self::Unfreeze => {
                "Unfreezing the token account did not complete. Check your connection and try again."
            }
            Self::DestroyFrozenFunds => {
                "Destroying the frozen tokens did not complete. Check your connection and try again."
            }
            Self::Pause => {
                "Pausing the token did not complete. Check your connection and try again."
            }
            Self::Resume => {
                "Resuming the token did not complete. Check your connection and try again."
            }
            Self::SetPrice => {
                "Setting the token price did not complete. Check your connection and try again."
            }
            Self::Purchase => {
                "The token purchase did not complete. Check your connection and try again."
            }
            Self::ConfigUpdate => {
                "Updating the token settings did not complete. Check your connection and try again."
            }
            Self::Unrecognized { .. } => {
                "The token operation did not complete. Check your connection and try again."
            }
        }
    }

    /// The user-facing sentence for Platform refusing this operation.
    fn rejection_message(self) -> &'static str {
        match self {
            Self::Claim => {
                "The platform did not accept this token claim. Check that this identity has \
                 rewards to claim, then try again."
            }
            Self::Mint => {
                "The platform did not accept this mint. Check the amount and that this identity is \
                 allowed to mint this token, then try again."
            }
            Self::Burn => {
                "The platform did not accept this burn. Check the amount against your balance and \
                 that this identity is allowed to burn this token, then try again."
            }
            Self::Transfer => {
                "The platform did not accept sending these tokens. Check the recipient and the \
                 amount against your balance, then try again."
            }
            Self::Freeze => {
                "The platform did not accept this freeze. Check the identity to freeze and that \
                 this identity is allowed to freeze this token, then try again."
            }
            Self::Unfreeze => {
                "The platform did not accept this unfreeze. Check that the identity's tokens are \
                 frozen and that this identity is allowed to unfreeze them, then try again."
            }
            Self::DestroyFrozenFunds => {
                "The platform did not accept destroying the frozen tokens. Check that the \
                 identity's tokens are frozen and that this identity is allowed to destroy them, \
                 then try again."
            }
            Self::Pause => {
                "The platform did not accept pausing this token. Check that the token is active \
                 and that this identity is allowed to pause it, then try again."
            }
            Self::Resume => {
                "The platform did not accept resuming this token. Check that the token is paused \
                 and that this identity is allowed to resume it, then try again."
            }
            Self::SetPrice => {
                "The platform did not accept the new token price. Check the price and that this \
                 identity is allowed to set it, then try again."
            }
            Self::Purchase => {
                "The platform did not accept this token purchase. Check the current price, the \
                 amount and your credit balance, then try again."
            }
            Self::ConfigUpdate => {
                "The platform did not accept this token settings change. Check the new value and \
                 that this identity is allowed to change it, then try again."
            }
            Self::Unrecognized { .. } => {
                "The platform did not accept this token action. Check your input, then try again."
            }
        }
    }
}

/// Why the wallet could not quote the largest amount an operation accepts.
#[derive(Debug, Error)]
pub enum SpendLimitQueryError {
    /// The wallet refused the quote.
    #[error(transparent)]
    Wallet(#[from] Box<platform_wallet::error::PlatformWalletError>),
    /// A trial build failed for a reason other than the amount.
    #[error(transparent)]
    Build(
        #[from]
        dash_sdk::dpp::key_wallet::wallet::managed_wallet_info::transaction_builder::BuilderError,
    ),
}

/// Why an existing DashPay `contactInfo` payload could not be preserved.
#[derive(Debug, Error)]
pub enum ContactInfoReadError {
    /// The private payload was present with a shape this client does not understand.
    #[error("contactInfo privateData has an unexpected type")]
    UnexpectedPrivateDataType,
    /// The private payload was present but could not be decrypted with its derived key.
    #[error("contactInfo privateData decryption failed")]
    DecryptFailed,
    /// Decryption succeeded, but the plaintext is not a format this client understands.
    #[error("contactInfo privateData deserialization failed")]
    DeserializeFailed,
}

/// Typed failures while restoring persisted Core transaction history.
#[derive(Debug, Error)]
pub enum WalletTransactionHistoryError {
    /// The upstream persistence implementation could not read or decode data.
    #[error("upstream transaction persistence failed")]
    Persistence {
        #[source]
        source: platform_wallet::changeset::PersistenceError,
    },
    /// A record was removed between key enumeration and the record lookup.
    #[error("transaction record {txid} disappeared during hydration")]
    RecordMissing { txid: dash_sdk::dpp::dashcore::Txid },
    /// One or more persisted rows could not be decoded during hydration.
    #[error("{skipped_rows} transaction history rows could not be loaded")]
    RowsSkipped { skipped_rows: usize },
}

/// An identity save that landed, but that the wallet store could not confirm
/// as belonging to no wallet. Reported to whoever asked for the save.
#[derive(Debug, Clone, Error)]
pub enum IdentitySaveWarning {
    /// The record kept the wallet link it already had; the wallet store's
    /// own error says why.
    #[error("{source}")]
    WalletLinkKept {
        #[source]
        source: std::sync::Arc<TaskError>,
    },
    /// The record was already wallet-free and was rewritten as such.
    #[error(
        "An identity was saved, but this device's wallet data does not yet confirm that it belongs to no wallet. Restart the application to complete the update."
    )]
    WalletFreeUnconfirmed {
        #[source]
        source: std::sync::Arc<TaskError>,
    },
}

/// Redacted diagnostic for a backend task that panicked or was cancelled.
/// Shared, so one stopped task batch can report it for each of its tasks.
#[derive(Clone)]
pub struct BackendTaskJoinError {
    source: std::sync::Arc<tokio::task::JoinError>,
}

impl From<tokio::task::JoinError> for BackendTaskJoinError {
    fn from(source: tokio::task::JoinError) -> Self {
        Self {
            source: std::sync::Arc::new(source),
        }
    }
}

impl fmt::Debug for BackendTaskJoinError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("BackendTaskJoinError")
            .field("task_id", &self.source.id())
            .field("cancelled", &self.source.is_cancelled())
            .field("panicked", &self.source.is_panic())
            .finish()
    }
}

impl fmt::Display for BackendTaskJoinError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.source.is_cancelled() {
            formatter.write_str("backend task was cancelled")
        } else {
            formatter.write_str("backend task panicked")
        }
    }
}

impl std::error::Error for BackendTaskJoinError {}

/// Networks whose wallet data only v1.0.0-weekly.20261117 can still convert,
/// displayed as the network chooser names them (e.g. `Testnet, Devnet`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpgradeReleaseNetworks(pub Vec<Network>);

impl fmt::Display for UpgradeReleaseNetworks {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (index, network) in self.0.iter().enumerate() {
            if index > 0 {
                formatter.write_str(", ")?;
            }
            formatter.write_str(crate::ui::network_chooser_screen::chooser_network_label(
                *network,
            ))?;
        }
        Ok(())
    }
}

/// Why the startup probe could not determine a database's lineage.
#[derive(Debug, Error)]
pub enum WalletDataCheckError {
    /// The database or one of its recovery files could not be inspected.
    #[error("Could not read metadata for {path:?}.")]
    Metadata {
        path: std::path::PathBuf,
        #[source]
        source: std::io::Error,
    },
    /// SQLite could not open the database or read its migration history.
    #[error("Could not read the database migration history.")]
    Sqlite(#[from] rusqlite::Error),
    /// The history read still failed on the connection allowed to recover the journal.
    #[error("Could not read the database migration history after attempting journal recovery.")]
    JournalRecovery(#[source] rusqlite::Error),
}

impl WalletDataCheckError {
    fn startup_recovery_advice(&self) -> &'static str {
        match StorageFailure::in_chain(self) {
            Some(StorageFailure::InUse) => {
                "Another program is using the file. Close the other program, such as another copy of Dash Evo Tool, then start Dash Evo Tool again."
            }
            Some(StorageFailure::Full) => {
                "Free up space on the disk that contains the file, then start Dash Evo Tool again."
            }
            Some(StorageFailure::Unavailable) => {
                "Make sure the drive that contains the file is connected and available, then start Dash Evo Tool again."
            }
            Some(StorageFailure::OutOfMemory) => {
                "Close other programs to free up memory, then start Dash Evo Tool again."
            }
            Some(StorageFailure::AccessDenied) | None => {
                "Make sure your account has permission to open this file, then start Dash Evo Tool again."
            }
        }
    }
}

/// Lets `?` on a joined task keep the panic message out of the error.
impl From<tokio::task::JoinError> for TaskError {
    fn from(source: tokio::task::JoinError) -> Self {
        Self::JoinError(source.into())
    }
}

/// Dash Core RPC error code: wallet file not specified (multi-wallet node).
const RPC_WALLET_NOT_SPECIFIED: i32 = -19;

/// Some expired upgrade backups remain after a retention setting save.
pub(crate) const BACKUP_RETENTION_SAVED_CLEANUP_INCOMPLETE: &str = "Your backup retention setting was saved, but some old upgrade backups could not be deleted. The app tries again the next time it opens your wallet data.";

/// Shown when a read must wait for the masternode list: the message of
/// [`TaskError::MasternodeListNotReady`] and [`TaskError::MasternodeListSyncPending`].
pub(crate) const NETWORK_STILL_SYNCING: &str =
    "The network is still syncing. Please wait a moment and try again.";

/// Shown whenever another window or session holds the wallet database.
pub(crate) const WALLET_DATA_IN_USE: &str = "Your wallet data is open in another Dash Evo Tool window or command-line session. Close it and try again.";

/// Shown when the network could not be asked whether a username is free: the
/// message of [`TaskError::UsernameAvailabilityCheckFailed`] and the text of
/// the availability row that reports the same failure.
pub(crate) const USERNAME_AVAILABILITY_CHECK_FAILED: &str =
    "Availability can't be checked right now. Check your internet connection and try again.";

/// App-level error envelope for backend tasks.
#[derive(Debug, Error)]
pub enum TaskError {
    #[error("Loaded {stored} identities from your wallet. Skipped {skipped} node identities. Open Masternodes to load the first skipped node.")]
    WalletSearchSkippedNodes {
        stored: u32,
        skipped: u32,
        #[source]
        source: Box<TaskError>,
    },
    #[error("This identity belongs to a masternode or evonode. Load it in Masternodes → Nodes with its payout or owner key.")]
    NodeRequiresMasternodeImport {
        identity_id: dash_sdk::platform::Identifier,
        node_type: crate::model::qualified_identity::IdentityType,
    },
    #[error("The token creation check took too long. Check the connection and try checking again.")]
    TokenCreatorReadTimeout { #[source] source: tokio::time::error::Elapsed },
    #[error("The {section} step needs a correction. {field}: {issue}", section = .source.section.label(), field = .source.field, issue = .source.issue)]
    InvalidTokenDraft { #[source] source: Box<crate::model::token_creator::DraftError> },
    #[error("The creation details have changed. Prepare and review the token again before creating it.")]
    TokenCreatorChanged,
    #[error("The owner identity was not found on this network. Choose a different identity or refresh it and try again.")]
    TokenCreatorOwnerNotFound,
    #[error("This signing key is unavailable or no longer allowed. Unlock its wallet or choose a current authentication key.")]
    TokenCreatorKeyUnavailable,
    #[error("The owner has {available} credits and the registration charge alone is {required} credits. Add credits before creating the token.")]
    TokenCreatorInsufficientCredits { available:u64,required:u64 },
    #[error("A token creation is already running or awaiting confirmation. Check its status before starting another.")]
    TokenCreatorBusy,
    #[error("The previous token still needs a local save. Restore its local receipt before creating another token.")]
    TokenCreatorRepairRequired { #[source] source: Box<TaskError> },
    #[error("The token creation record could not be saved. Free space in the app's data folder and check the status before trying again.")]
    TokenCreatorJournal { #[source] source: crate::wallet_backend::KvAdapterError },
    #[error("The token creation could not be locked safely. Close other app instances and try again.")]
    TokenCreatorLock { #[source] source: std::io::Error },
    #[error("The creation request was not sent. Wait for a connection, then prepare and confirm the token again.")]
    TokenCreatorNotSent { #[source] source: Box<dash_sdk::Error> },
    #[error("The network could not find group member {member_id}. Correct the member ID and prepare the token again.")]
    RegistrationGroupMemberNotFound { member_id: Identifier, #[source] source: Box<SdkError> },
    #[error("Registration failed for contract {contract_id} on {network}. {source}")]
    TokenCreatorRejected { network: Network, owner: Identifier, contract_id: Identifier, #[source] source: std::sync::Arc<TaskError> },
    #[error("{}", crate::model::token_creator::registration::RegistrationStatus::reported(source.consensus_error()).pending_message(*network, *contract_id))]
    TokenCreatorUnconfirmed { network: Network, contract_id: dash_sdk::platform::Identifier, #[source] source: Box<dash_sdk::Error> },
    #[error("Contract {contract_id} on {network} contains different settings from this review. Inspect the existing contract before preparing any new token.")]
    TokenCreatorConflict { network: Network, contract_id: dash_sdk::platform::Identifier },
    /// A verified network is older than DET's supported range.
    #[error("This network is running an older version that this app no longer supports. Wait for the network to upgrade, or choose another network in Settings.")]
    PlatformNetworkTooOld { verified_version: u32 },

    /// The wallet backend has not finished starting up yet. The lazy-init gate
    /// in [`AppContext::wallet_backend`](crate::context::AppContext::wallet_backend)
    /// returns this while the backend is still being built; every wallet and
    /// identity task degrades through it until the backend is ready.
    #[error("Your wallet is still starting up. Please wait a moment and try again.")]
    WalletBackendNotYetWired,

    /// Clearing saved wallet data requires the fully-wired backend because it
    /// owns the complete set of secret-bearing stores and live secret caches.
    #[error(
        "Your saved wallet data cannot be cleared because your wallet is not ready. Please wait a moment, or restart the application, then try again."
    )]
    WalletDataClearUnavailable,

    #[error(
        "Your wallet data is being cleared. Wait for it to finish, then try unlocking the wallet again."
    )]
    WalletUnlockDuringClear,

    /// Clearing saved wallet data was refused before anything was deleted: a
    /// wallet unlock, bootstrap, shielded bind, payment, signing that re-wraps
    /// a legacy secret, or sync was still running. `source` is upstream's refusal, absent
    /// when DET's own operation gate refused. Clearing again once it has
    /// finished deletes everything.
    #[error(
        "Another wallet task is still running, so nothing was cleared. Wait for it to finish, then clear your data again."
    )]
    WalletDataClearShieldedBusy {
        #[source]
        source: Option<std::sync::Arc<platform_wallet::error::PlatformWalletError>>,
    },

    /// Clearing saved wallet data stopped because the shielded reset failed.
    /// Nothing DET stores was deleted, but upstream may have reset part of the
    /// shielded store (the commitment tree before a failed subwallet purge,
    /// or part of either) and always drops its in-memory sync state, so the
    /// shielded balance resynchronizes.
    #[error(
        "Clear Database stopped because the shielded balance file at \"{path}\" could not be reset. \
        Your wallets and keys are still saved. Some local shielded balance data may already have been removed. \
        Check that your disk has free space and that the app can write to its data folder. Restart the app and try clearing again. \
        If it keeps failing, first wait at least 15 minutes after your most recent shielded payment, transfer, unshield or withdrawal, including those to your own wallets, because this file also keeps the records of shielded operations that are still pending. \
        Then close the app and back up the file together with any matching files ending in -wal, -shm, or -journal, keeping their names. \
        Delete the file and those matching files manually. \
        Deleting the file means your shielded balances must sync again. Reopen the app, connect to the network and unlock your wallets if needed. \
        Wait for the sync to finish, then check your shielded balances to confirm the rebuild and clear your data again. \
        Do not repeat a payment that arrived, and do not resend one you are unsure about based on the balance alone.",
        path = .path.display()
    )]
    WalletDataClearShieldedResetFailed {
        path: std::path::PathBuf,
        #[source]
        source: std::sync::Arc<platform_wallet::error::PlatformWalletError>,
    },

    /// Clearing saved wallet data was refused before anything was deleted: no
    /// shielded coordinator is configured, so the shielded store cannot be
    /// reset.
    #[error(
        "Clear Database stopped before deleting any data because the shielded balance file at \"{path}\" was unavailable. \
        Check that your disk has free space and that the app can write to its data folder. Restart the app and try clearing again. \
        If it keeps failing, first wait at least 15 minutes after your most recent shielded payment, transfer, unshield or withdrawal, including those to your own wallets, because this file also keeps the records of shielded operations that are still pending. \
        Then close the app. If the file exists, back up the file together with any matching files ending in -wal, -shm, or -journal, keeping their names. \
        Delete the file and those matching files manually. \
        Deleting the file means your shielded balances must sync again. Reopen the app, connect to the network and unlock your wallets if needed. \
        Wait for the sync to finish, then check your shielded balances to confirm the rebuild and clear your data again. \
        Do not repeat a payment that arrived, and do not resend one you are unsure about based on the balance alone.",
        path = .path.display()
    )]
    WalletDataClearShieldedUnavailable { path: std::path::PathBuf },

    /// Clearing saved wallet data ran to completion, but at least one
    /// secret-bearing delete failed, so some data may still be on disk.
    #[error(
        "Some of your saved wallet data could not be deleted. Restart the application, then try clearing your data again."
    )]
    WalletDataClearIncomplete {
        /// Number of individual deletes that failed during the clear.
        failed: usize,
        #[source]
        first_error: Box<TaskError>,
    },

    /// A wallet operation was requested before its wallet had finished loading
    /// into the wallet backend. Distinct from
    /// [`Self::WalletBackendNotYetWired`]: the backend is ready, but this
    /// particular wallet is not yet registered with it (still loading, or
    /// skipped during load). User-actionable — waiting and retrying resolves it.
    #[error("The wallet \"{wallet_label}\" is still loading. Please wait a moment and try again.")]
    WalletNotLoaded {
        /// Display alias for the affected wallet, or a fallback hex prefix of
        /// the seed hash when no alias has been set. With several wallets
        /// loaded, this is the only thing that says *which* one to wait for.
        wallet_label: String,
    },

    /// A wallet operation was requested for a password-protected wallet that
    /// is still locked. A locked wallet is not registered with the wallet
    /// backend, and unlike [`Self::WalletNotLoaded`] waiting never changes
    /// that: only unlocking it does.
    #[error("The wallet \"{wallet_label}\" is locked. Unlock it with its password and try again.")]
    WalletLockedNotLoaded {
        /// Display alias for the affected wallet, with the same seed-hash
        /// fallback as [`Self::WalletNotLoaded`].
        wallet_label: String,
    },

    /// An internal wallet-state inconsistency: the wallet backend's records
    /// disagree with each other in a way that should never happen (a wallet
    /// present in one place but missing from another, or an account that just
    /// could not be read back after being created). The technical specifics
    /// live in `Debug` and the logs, never in the message.
    #[error(
        "Your wallet data could not be read correctly. Please restart the application and try again."
    )]
    WalletStateInconsistent,

    /// A short-lived signable wallet could not be built from the HD seed. DET
    /// needs it to derive the hardened account xpubs the watch-only live
    /// wallet cannot derive itself, so a failure here means the seed material
    /// could not be turned into a usable wallet. The technical cause lives in
    /// `Debug` and the logs.
    #[error(
        "Your wallet data could not be read correctly. Please restart the application and try again."
    )]
    SeedWalletBuildFailed {
        #[source]
        source: dash_sdk::dpp::key_wallet::Error,
    },

    /// Provisioning an identity-funding account (the registration account or a
    /// per-identity top-up account) failed while deriving its key or
    /// registering it with the wallet. The technical cause lives in `Debug`
    /// and the logs.
    #[error(
        "Your wallet data could not be read correctly. Please restart the application and try again."
    )]
    IdentityFundingAccountProvisionFailed {
        #[source]
        source: dash_sdk::dpp::key_wallet::Error,
    },

    /// An identity-funding account was derived but could not be saved. Saving
    /// it is what lets a restart find the account again, so the operation is
    /// stopped rather than left able to strand a funding lock the app could no
    /// longer spend. Covers non-retryable store failures (constraint, fatal);
    /// retryable ones use [`Self::IdentityFundingAccountPersistBusy`].
    #[error(
        "Your wallet could not save the information it needs for this payment. Restart the application and try again."
    )]
    IdentityFundingAccountPersistFailed {
        #[source]
        source: Box<platform_wallet::changeset::PersistenceError>,
    },

    /// Like [`Self::IdentityFundingAccountPersistFailed`], but the store kept
    /// reporting a retryable condition until the retry budget ran out. Upstream
    /// classifies a busy database and a full disk alike, so the copy names both.
    #[error(
        "Your wallet could not save the information it needs for this payment because its data is busy or the disk is full. Close any other copy of Dash Evo Tool, make sure there is free disk space, and try again."
    )]
    IdentityFundingAccountPersistBusy {
        #[source]
        source: Box<platform_wallet::changeset::PersistenceError>,
    },

    /// Single-key wallets are not supported in this version. Their data is
    /// preserved; HD (recovery-phrase) wallets remain fully functional.
    #[error(
        "Single-key wallets are not supported in this version. \
        Your single-key wallet data is preserved and will work again in a \
        future update. To manage funds now, use an HD (recovery-phrase) wallet."
    )]
    SingleKeyWalletsUnsupported,

    /// A payment requested a manually set network fee, which the current
    /// wallet engine cannot honor. Rejected explicitly rather than silently
    /// ignored, so the fee actually paid always matches what the user set.
    #[error(
        "Setting the network fee manually is not available in this version. \
        Send the payment without a manual fee and the wallet will add the \
        network fee automatically."
    )]
    WalletPaymentOptionUnsupported,

    /// A fatal persisted-load failure prevented the wallet backend from
    /// restoring locally saved wallet state during startup.
    #[error(
        "Saved wallet data appears damaged and cannot be loaded. Restore the wallet from its recovery phrase to keep using it."
    )]
    WalletLocalDataLoadFailed {
        #[source]
        source: std::sync::Arc<platform_wallet::error::PlatformWalletError>,
    },

    /// A wallet operation failed inside the upstream wallet runtime.
    #[error("The wallet service could not complete this operation. Please retry in a moment.")]
    WalletBackend {
        #[source]
        source: std::sync::Arc<platform_wallet::error::PlatformWalletError>,
    },

    #[error("No funds were sent. Check the payment details and your wallet balance before trying again.")]
    WalletPaymentRefusedBeforeDispatch {
        #[source]
        source: Box<platform_wallet::error::PlatformWalletError>,
    },

    #[error("Your wallet has already reserved funds for this payment. Wait for your wallet to update, then resume the existing funding lock.")]
    WalletPaymentFundingLockHeld {
        #[source]
        source: Box<platform_wallet::error::PlatformWalletError>,
    },

    /// A core transaction broadcast returned an ambiguous outcome — the
    /// transaction may already be on the network. Carved out of
    /// [`Self::WalletBackend`], whose "please retry" advice would invite a
    /// double-spend here: upstream keeps the spent inputs reserved precisely so
    /// a re-submission cannot go through, and a sync or the reservation TTL
    /// reconciles the real outcome.
    ///
    /// The shielded siblings are [`Self::ShieldedConfirmationUnknown`] and the
    /// per-operation `*ConfirmationUnknown` variants.
    #[error(
        "Your transaction was sent but the confirmation could not be verified. Wait a moment, then refresh your balance before sending it again."
    )]
    TransactionConfirmationUnknown {
        /// The transaction whose outcome is unknown, on the paths that know it.
        /// `None` for the upstream orchestrators (identity registration and
        /// top-up, platform-address funding, asset-lock creation), which build
        /// and broadcast their funding transaction internally and surface no
        /// id — those outcomes cannot be watched for until upstream exposes it.
        txid: Option<dash_sdk::dpp::dashcore::Txid>,
        #[source]
        source: Box<platform_wallet::error::PlatformWalletError>,
    },

    /// The wallet could not assemble and sign a payment transaction, for a
    /// reason other than insufficient balance or too many inputs (those get
    /// their own variants below — [`Self::InsufficientFunds`] and
    /// [`Self::WalletPaymentTooManyInputs`] — so this message never has to
    /// give balance advice for a non-balance failure).
    #[error("The payment could not be prepared. Please review the amount and recipient, then try again.")]
    WalletPaymentBuildFailed {
        #[source]
        source: Box<
            dash_sdk::dpp::key_wallet::wallet::managed_wallet_info::transaction_builder::BuilderError,
        >,
    },

    /// The non-broadcasting asset-lock builder probe could not determine a safe Max.
    #[error(
        "The wallet's available amount could not be checked. Wait a moment and try again."
    )]
    AssetLockBalanceQueryFailed {
        #[source]
        source: Box<
            dash_sdk::dpp::key_wallet::wallet::managed_wallet_info::transaction_builder::BuilderError,
        >,
    },

    /// The payment would need more individual unspent outputs than fit in a
    /// single standard transaction.
    #[error(
        "This payment needs to combine {count} small amounts from your wallet into one transaction, which is more than the {max} the network allows at once. Try sending a smaller amount, or consolidate your funds first by sending part of your balance to yourself."
    )]
    WalletPaymentTooManyInputs { count: usize, max: usize },

    /// An asset lock would need more individual unspent outputs than the
    /// network accepts in one asset-lock transaction. Shared by every
    /// asset-lock funding path (identity registration and top-up,
    /// Platform-address funding, shielding, direct locks), so the text names
    /// no single operation.
    #[error(
        "This amount needs to combine {count} small amounts from your wallet into one transaction, which is more than the {max} the network accepts. Try a smaller amount, or consolidate your funds first by sending part of your balance to yourself."
    )]
    AssetLockTooManyInputs { count: usize, max: usize },

    /// Upstream refused a built transfer or a resume; changing the requested
    /// amount cannot change the inputs already selected for that transaction.
    #[error(
        "This transfer could not be sent or resumed because it combines {count} small amounts from your wallet; the network accepts at most {max}. Wait for your wallet to finish updating and check whether the transfer completed. If it did not, start a new transfer for a smaller amount, or combine part of your balance by sending it to yourself."
    )]
    AssetLockTransferTooManyInputs {
        count: usize,
        max: usize,
        #[source]
        source: Box<platform_wallet::error::PlatformWalletError>,
    },

    /// An asset lock of this amount could only be funded together with coins
    /// that are neither confirmed nor InstantSend locked yet. `waiting` is
    /// the total value of those coins the build would spend, in duffs: not
    /// the requested amount and not the shortfall. Nothing was built or sent,
    /// and the same amount works once those coins confirm. Shared by every
    /// asset-lock funding path, so the text names no single operation.
    #[error(
        "This amount would use {waiting_dash} of your funds that are still waiting to be confirmed. Wait a few minutes for the confirmation, then try again.",
        waiting_dash = format_duffs_as_dash(*.waiting)
    )]
    AssetLockFundsAwaitingConfirmation {
        waiting: u64,
        /// The wallet's own refusal when a build or resume reported it. `None`
        /// for the check made before the unlock prompt, which finds the same
        /// condition on a trial build and has no wallet error to keep.
        #[source]
        source: Option<Box<platform_wallet::error::PlatformWalletError>>,
    },

    /// A Core payment could only be funded together with coins that are
    /// neither confirmed nor InstantSend locked yet, which the wallet does not
    /// spend. `waiting` is their total value in duffs. Nothing was reserved,
    /// signed or sent, and the same payment works once those coins confirm.
    #[error(
        "This payment would use {waiting_dash} of your funds that are still waiting to be confirmed. Wait a few minutes for the confirmation, then try again.",
        waiting_dash = format_duffs_as_dash(*.waiting)
    )]
    CoreFundsAwaitingConfirmation {
        waiting: u64,
        #[source]
        source: Box<platform_wallet::error::PlatformWalletError>,
    },

    /// The wallet built a funding transaction but could not save it before
    /// sending, so it removed it again. Nothing was sent and no funds left
    /// the wallet.
    #[error(
        "Your wallet could not save this funding transaction, so nothing was sent and your funds are unchanged. Wait a moment, then try again; if it keeps failing, restart the app."
    )]
    AssetLockNotSent {
        #[source]
        source: Box<platform_wallet::error::PlatformWalletError>,
    },

    /// As [`Self::AssetLockNotSent`], but the wallet's store refused the
    /// funding transaction for good: the same request meets the same refusal.
    #[error(
        "Your wallet could not save this funding transaction, so nothing was sent and your funds are unchanged. Trying again will not help. Choose a different way to fund this."
    )]
    AssetLockNotSentPermanently {
        #[source]
        source: Box<platform_wallet::error::PlatformWalletError>,
    },

    /// A top-up of an identity built or resumed its funding transaction, then
    /// failed before the result was known. The
    /// funding transaction (`out_point`) stays saved for that identity, so a
    /// new one must not be built. `source` is the failure as it would have
    /// been reported alone.
    #[error(
        "The top-up of identity {identity_id} did not finish, and its funds are saved in a funding transaction for this identity. Do not pay again: start the top-up again and choose the saved funding."
    )]
    IdentityTopUpFundingSaved {
        identity_id: dash_sdk::platform::Identifier,
        /// The wallet that holds the funding transaction.
        wallet: crate::model::wallet::WalletSeedHash,
        out_point: dashcore::OutPoint,
        #[source]
        source: Box<TaskError>,
    },

    /// A wallet holds a funding transaction for a top-up of this identity that
    /// is not used up: left by an unfinished top-up, or created beforehand. A
    /// new top-up from the wallet balance is refused until the saved funding
    /// is used, so the identity is not paid for twice.
    #[error(
        "Funds for a top-up of identity {identity_id} are already in a saved funding transaction, which may be in another of your wallets. Use the saved funding to finish the top-up instead of paying again."
    )]
    IdentityTopUpFundingExists {
        identity_id: dash_sdk::platform::Identifier,
        /// The wallet that holds the funding transaction.
        wallet: crate::model::wallet::WalletSeedHash,
        out_point: dashcore::OutPoint,
    },

    /// Another top-up of this identity from a wallet's funding is still being
    /// made, so this one was not started.
    #[error(
        "A top-up of identity {identity_id} is already in progress. Wait for it to finish, check the identity's balance, then top up again if it is still needed."
    )]
    IdentityTopUpAlreadyRunning {
        identity_id: dash_sdk::platform::Identifier,
    },

    /// The saved funding of a wallet could not be read, so whether funds for a
    /// top-up of this identity are already saved is unknown: a new funding is
    /// not built, and a failed top-up is not reported as safe to repeat.
    #[error(
        "The app could not check whether funds for a top-up of identity {identity_id} are saved in one of your wallets. Wait a moment, then open the identity's top-up again and use any saved funding it lists instead of paying again."
    )]
    IdentityTopUpFundingUnchecked {
        identity_id: dash_sdk::platform::Identifier,
        /// The wallet whose saved funding could not be read.
        wallet: crate::model::wallet::WalletSeedHash,
        #[source]
        source: Box<TaskError>,
        /// The top-up's own failure, when the check followed one.
        top_up_failure: Option<Box<TaskError>>,
    },

    /// A funding transaction was requested for a top-up without the identity
    /// it pays; nothing was built.
    #[error(
        "This funding must name the identity it pays, so it was not created. Top up from the identity's own top-up screen instead."
    )]
    AssetLockBuildNeedsIdentity,

    /// The wallet reports the funding transaction as already used, but not
    /// whether the operation it was meant for completed.
    #[error(
        "This funding was already used, and the app cannot tell whether the operation finished. Check the balance of the identity or address before funding it again."
    )]
    AssetLockCompletionUnconfirmed {
        #[source]
        source: Box<platform_wallet::error::PlatformWalletError>,
    },

    /// A saved funding transaction records no identity it was meant to top
    /// up (it was recovered from the chain, or saved by an older version), so
    /// DET cannot use it for a top-up. Nothing was sent.
    #[error(
        "This saved funding transaction does not say which identity it was meant for, so it cannot be used for this top-up. Fund the top-up from your wallet balance instead; the saved funding stays in your wallet."
    )]
    AssetLockWithoutIdentity {
        #[source]
        source: Box<platform_wallet::error::PlatformWalletError>,
    },

    /// A saved funding transaction was prepared to top up another identity
    /// than the one chosen. Nothing was sent.
    #[error(
        "This saved funding transaction was prepared for a different identity or purpose, so it cannot be used for this top-up. Choose a different one, or fund the top-up from your wallet balance instead."
    )]
    AssetLockForAnotherIdentity {
        #[source]
        source: Box<platform_wallet::error::PlatformWalletError>,
    },

    /// The wallet's available amount is not quoted while another operation
    /// that moves the funds it is quoted from is in progress: one that can
    /// take or release its Core inputs (until it reserves them, no quote can
    /// see what it will take), or a shield from its Platform balance (until a
    /// sync pass reads the spend back, the balances still show it).
    #[error("{}", crate::model::spend_limit::SPEND_IN_PROGRESS_MESSAGE)]
    SpendInProgress,

    /// A Core send has no amount to offer as Max, for `reason`.
    #[error("{}", .reason.message())]
    CoreSendMaxUnavailable {
        reason: crate::model::spend_limit::CoreSendShortfall,
    },

    /// The search for the largest Core payment ran out of time before it
    /// proved any amount.
    #[error(
        "Checking the available amount took too long. Try again, or enter the amount yourself."
    )]
    SpendLimitTimedOut,

    /// The wallet could not quote the largest amount an operation accepts.
    #[error("The wallet's available amount could not be checked. Wait a moment and try again.")]
    SpendLimitQueryFailed {
        #[source]
        source: std::sync::Arc<SpendLimitQueryError>,
    },

    /// Shielding from Platform asked for more than the wallet's Platform
    /// addresses can fund once the shielding fee is kept back.
    /// `max_shieldable` is the shield planner's own maximum (net of the fee
    /// reserve), not the gross balance upstream's refusal reports.
    #[error(
        "Your Platform balance can shield at most {max_shieldable_dash} at the moment, because part of it pays the shielding fee. Use Max, or enter a smaller amount.",
        max_shieldable_dash = format_credits_as_dash(*.max_shieldable)
    )]
    ShieldFromPlatformCapacityExceeded {
        max_shieldable: u64,
        #[source]
        source: Box<platform_wallet::error::PlatformWalletError>,
    },

    /// Shielding from Platform was refused for capacity, but a later planner
    /// snapshot covers the requested amount. The snapshot can miss a live
    /// input shortfall or differ from the snapshot that rejected the request.
    /// It does not establish which check failed, so no maximum is quoted and
    /// the message does not claim the whole Platform balance fell short.
    #[error(
        "The wallet could not shield this amount with its current balance information. Wait for your Platform balance to refresh, then try again."
    )]
    ShieldFromPlatformBalanceChanged {
        #[source]
        source: Box<platform_wallet::error::PlatformWalletError>,
    },

    /// Shielding from Platform was refused and the planner can shield
    /// nothing: no Platform address can keep the shielding fee back.
    #[error(
        "None of your Platform addresses can cover the shielding fee, so nothing can be shielded right now. Add funds to one of your Platform addresses, then try again."
    )]
    ShieldFromPlatformNothingShieldable {
        #[source]
        source: Box<platform_wallet::error::PlatformWalletError>,
    },

    /// The network rejected an identity-registration submission. Covers
    /// upstream SDK rejections (consensus errors, invalid IS-lock, key
    /// conflict, version mismatch, etc.) and asset-lock broadcast rejections
    /// surfaced during `register_identity_with_funding`.
    #[error(
        "Identity registration was rejected by the network. Your funds are safe and saved as a funding lock. To finish, start a new identity and choose to fund it from your existing asset lock."
    )]
    IdentityCreateRejected {
        #[source]
        source: Box<platform_wallet::error::PlatformWalletError>,
    },

    /// The network rejected a top-up submission for a specific identity.
    /// Covers upstream SDK rejections and asset-lock broadcast rejections
    /// surfaced during `top_up_identity_with_funding`.
    #[error(
        "Top-up was rejected by the network for identity {identity_id}. Please try again in a moment."
    )]
    IdentityTopUpRejected {
        identity_id: dash_sdk::platform::Identifier,
        #[source]
        source: Box<platform_wallet::error::PlatformWalletError>,
    },

    /// An identity op was attempted against an identity the wallet has not yet
    /// registered in its active set. Retrying the same op cannot help — the
    /// identity must be reloaded into the wallet first.
    #[error(
        "This identity is not ready to use in this wallet yet. Open the wallet's identities list, reload identity {identity_id}, then try again."
    )]
    IdentityNotManaged {
        identity_id: dash_sdk::platform::Identifier,
        #[source]
        source: Box<platform_wallet::error::PlatformWalletError>,
    },

    /// The wallet already holds another identity at this identity's index, and
    /// a wallet holds one identity per index (dashpay/platform#6689), so it
    /// cannot act for this one. Nothing was changed or sent.
    #[error(
        "This wallet already holds another identity in the place of identity {identity_id}, so it cannot act for it. Add funds to this identity from a different source, such as another wallet."
    )]
    IdentityWalletIndexHeld {
        identity_id: dash_sdk::platform::Identifier,
        identity_index: u32,
    },

    /// A top-up specified an HD index that does not match the identity's
    /// recorded wallet position. Using a wrong index would derive the wrong
    /// funding account, so the op is stopped before any funds move.
    ///
    /// `requested_index` / `wallet_index` are numeric diagnostics for logs and
    /// the `Debug` view only — kept out of the user-facing `Display` copy.
    #[error(
        "This identity's wallet position does not match what was requested, so the top-up was stopped to keep your funds safe. Open the wallet's identities list, reload identity {identity_id}, then try again."
    )]
    IdentityIndexMismatch {
        identity_id: dash_sdk::platform::Identifier,
        requested_index: u32,
        wallet_index: u32,
    },

    /// A wallet-funded top-up targeted an identity this wallet does not own
    /// (it has no HD funding slot here). Funding it from this wallet would
    /// derive an unrelated asset-lock account, so the op is stopped before any
    /// funds move.
    #[error(
        "This identity is not part of this wallet, so it cannot be topped up from it. Open the wallet that owns identity {identity_id}, then try again."
    )]
    IdentityNotWalletOwned {
        identity_id: dash_sdk::platform::Identifier,
    },

    /// A resumed funding lock was already spent by an earlier operation, so it
    /// cannot fund this top-up.
    #[error(
        "This saved funding transaction has already been used. Choose a different one, or fund the top-up from your wallet balance instead."
    )]
    AssetLockAlreadyUsed,

    /// A resumed funding lock is bound to a role that cannot pay for an
    /// identity outside this wallet — a registration slot of this wallet's own
    /// identity, an invitation voucher whose key the invitee holds, or a lock
    /// this wallet does not track at all.
    #[error(
        "This saved funding transaction cannot pay for an identity outside this wallet. Fund the top-up from your wallet balance instead."
    )]
    AssetLockNotEligibleForTopUp,

    /// A top-up of an identity outside this wallet was handed a funding mode
    /// this path cannot build — currently only the whole-account drain, which
    /// no flow here requests. Rejected before any funds move rather than
    /// quietly substituting a different funding mode.
    #[error(
        "This way of paying is not available when topping up an identity from another wallet. Enter the amount to add, or choose a saved funding transaction instead."
    )]
    TopUpFundingMethodUnsupported,

    /// A funding amount is smaller than the network fee taken from it, so the
    /// network would refuse it after the funds had already left the wallet.
    #[error(
        "This amount is too small to cover the network fee. Enter at least {minimum_dash} and try again.",
        minimum_dash = format_duffs_as_dash(*.minimum_duffs)
    )]
    AssetLockAmountBelowNetworkFee {
        amount_duffs: u64,
        minimum_duffs: u64,
    },

    /// A funding transaction that already exists is smaller than the network
    /// fee taken from it, so the network would refuse it on every attempt.
    #[error(
        "This funding is too small to cover the network fee of {minimum_dash}. Choose a larger one, or use a different funding method.",
        minimum_dash = format_duffs_as_dash(*.minimum_duffs)
    )]
    ExistingFundingBelowNetworkFee {
        amount_duffs: u64,
        minimum_duffs: u64,
    },

    /// The network fee a funding amount must cover could not be read for the
    /// protocol version in use, so the amount cannot be checked and is refused.
    #[error(
        "The network fee for this amount could not be checked. Update the app to the latest version and try again."
    )]
    AssetLockNetworkFeeUnavailable {
        #[source]
        source_error: Box<SdkError>,
    },

    /// The asset-lock proof finalization (InstantSend → ChainLock fallback)
    /// timed out without producing a usable proof for Platform.
    #[error(
        "The funding lock could not be confirmed in time. Your funds are safe and saved as a funding lock. Wait a minute, then start a new identity and choose to fund it from your existing asset lock."
    )]
    AssetLockFinalityTimeout {
        #[source]
        source: Box<platform_wallet::error::PlatformWalletError>,
    },

    /// An identity is absent from the wallet store's unowned scope immediately
    /// after being written there — so a record calling it wallet-free would
    /// not survive. Names only that, because the two causes are
    /// indistinguishable at this pin: upstream's out-of-wallet upsert skips a
    /// row already filed under a wallet, and it also swallows a persist
    /// failure and returns `Ok(())`. Both leave the same evidence and take
    /// the same remedies. Carries the identity id (data, not a message).
    #[error(
        "Identity {identity_id} could not be saved as belonging to no wallet, because this \
         device's wallet data still links it to a wallet. Open that wallet and load the identity \
         from there, or try again in a moment."
    )]
    UnownedIdentityMirrorMissing {
        identity_id: dash_sdk::platform::Identifier,
    },

    /// An identity is still in the wallet store's unowned scope immediately
    /// after being withdrawn from it — upstream's deletion write logs a
    /// persist failure and reports the removal as done regardless, so the
    /// readback is the only evidence it landed. The next boot's reconcile
    /// re-issues the withdrawal, which is what the message offers. Carries the
    /// identity id (data, not a message).
    #[error(
        "Identity {identity_id} was removed here, but this device's wallet data still lists it. \
         Restart the application to finish removing it."
    )]
    UnownedIdentityMirrorRemains {
        identity_id: dash_sdk::platform::Identifier,
    },

    /// The wallet storage backend could not read or write wallet data.
    #[error(
        "Could not access wallet data. Check available disk space and restart the application."
    )]
    WalletStorage {
        #[source]
        source: Box<platform_wallet_storage::WalletStorageError>,
    },

    /// Another process currently owns the wallet database write lock.
    #[error("{}", WALLET_DATA_IN_USE)]
    WalletStorageInUse {
        #[source]
        source: Box<platform_wallet_storage::WalletStorageError>,
    },

    /// A wallet database migration failed because the app is not allowed to
    /// write to its data folder (file permissions or a read-only disk).
    /// Retrying never fixes it, so it is terminal.
    #[error(
        "Could not open your wallet data because the app is not allowed to change its data folder. Make sure the folder is not on a read-only disk and that you have permission to change it, then restart the application."
    )]
    WalletStorageAccessDenied {
        #[source]
        source: Box<platform_wallet_storage::WalletStorageError>,
    },

    /// Wallet stores of these networks were written by a test build pinned to
    /// an unreleased storage layout. Only that release line's last build can
    /// still convert them, one network at a time when it is opened; this build
    /// never changes any store.
    #[error(
        "Your wallet data was created by an older test version of Dash Evo Tool and must be upgraded before this version can open it. Install Dash Evo Tool v1.0.0-weekly.20261117 from https://github.com/dashpay/dash-evo-tool/releases/tag/v1.0.0-weekly.20261117, and start it. In that version, open each of these networks and wait until each one finishes syncing: {networks}. Then return to this version."
    )]
    WalletDataNeedsUpgradeRelease { networks: UpgradeReleaseNetworks },

    /// Only the app database (no network store) was written by a test build
    /// pinned to an unreleased storage layout; that release line's last build
    /// converts it on start. This build never changes the file.
    #[error(
        "Your app data was created by an older test version of Dash Evo Tool and must be upgraded before this version can open it. Install Dash Evo Tool v1.0.0-weekly.20261117 from https://github.com/dashpay/dash-evo-tool/releases/tag/v1.0.0-weekly.20261117, start it once, and then return to this version."
    )]
    AppDataNeedsUpgradeRelease { database: std::path::PathBuf },

    /// The check for data only an earlier release can upgrade could not read
    /// this database, so nothing is opened: if it is on that layout, opening
    /// the app database would leave it unconvertible.
    #[error(
        "Dash Evo Tool could not read your saved data in {database}. {advice}",
        database = .database.display(),
        advice = .source.startup_recovery_advice()
    )]
    WalletDataCheckFailed {
        database: std::path::PathBuf,
        #[source]
        source: WalletDataCheckError,
    },

    /// SQLite confirmed damage in a per-network wallet store.
    #[error(
        "The wallet data file at \"{database}\" is damaged. Close all copies of Dash Evo Tool and back up the file together with any matching files ending in -wal, -shm, or -journal. \
         If you have a working backup, move the damaged file and its matching files out of the data folder. Restore the working backup to the original file name and location, with its own matching files, then start the app again. \
         Dash Evo Tool may also have saved older copies of this file before an upgrade, in the backups/auto folder of the data folder or next to the file with names that start with the file's name. Such a copy may be out of date or unusable. \
         If you have no working backup, first wait until the recipients of payments you sent recently have confirmed that they arrived. Before deleting this file, make sure you have copies of every identity private key you entered or generated yourself, including keys you added later to identities created from your wallets. Identities that belong to your wallets can be found again with their recovery phrases, but keys you entered or generated yourself must be added again from your copies. If you accept losing records kept only on this device, such as pending payments, delete the damaged file manually along with its matching files, then start the app again. \
         Dash Evo Tool creates an empty file when you open that network. You may need to restore your wallets and sync again. Syncing cannot bring back records saved only on this device.",
        database = .database.display()
    )]
    WalletDataCheckCorrupt {
        database: std::path::PathBuf,
        #[source]
        source: rusqlite::Error,
    },

    /// SQLite confirmed damage in the shared app database.
    #[error(
        "The app data file at \"{database}\" is damaged. Close all copies of Dash Evo Tool and back up the file together with any matching files ending in -wal, -shm, or -journal. \
         If you have a working backup, move the damaged file and its matching files out of the data folder. Restore the working backup to the original file name and location, with its own matching files, then start the app again. \
         Dash Evo Tool may also have saved older copies of this file before an upgrade, in the backups/auto folder of the data folder or next to the file with names that start with the file's name. Such a copy may be out of date or unusable. \
         If you have no working backup, first wait until the recipients of payments you sent recently have confirmed that they arrived. Before deleting this file, make sure you have the recovery phrases for your wallets and copies of any private keys you imported. You may need them to regain access to your funds. \
         If you accept losing app settings, wallet names and other details that the network cannot restore, delete the damaged file manually along with its matching files, then start the app again. Dash Evo Tool creates a new file, and you may need to add your wallets and keys again.",
        database = .database.display()
    )]
    AppDataCheckCorrupt {
        database: std::path::PathBuf,
        #[source]
        source: rusqlite::Error,
    },

    /// A database needed recovery before its history could be read.
    #[error(
        "Dash Evo Tool could not finish checking the file at \"{database}\" after an interrupted write. Leave the file and its matching files together. Make sure the disk has free space and that you can change the file and its folder, then restart the app.",
        database = .database.display()
    )]
    WalletDataJournalRecoveryFailed {
        database: std::path::PathBuf,
        #[source]
        source: rusqlite::Error,
    },

    /// Persisted Core transaction rows could not be read through the upstream
    /// wallet persistence API during wallet registration.
    #[error(
        "Could not load this wallet's transaction history. Your balance is unaffected. Restart the application and try again."
    )]
    WalletTransactionHistoryLoad {
        #[source]
        source: WalletTransactionHistoryError,
    },

    /// Some persisted transaction rows were unreadable, but wallet
    /// registration and balance hydration completed.
    #[error(
        "Some of this wallet's transaction history could not be loaded. Your balance is unaffected. Restart the application and try again."
    )]
    WalletTransactionHistoryPartial {
        #[source]
        source: WalletTransactionHistoryError,
    },

    /// The on-disk wallet database was written by a newer build of the app
    /// than the one running, so this build cannot open it. Distinct from
    /// [`Self::WalletStorage`] because restarting or freeing disk space never
    /// resolves a forward-version database — only updating the app does.
    ///
    /// `found` / `max_supported` are numeric diagnostics for logs and the
    /// `Debug` view only; they are deliberately kept out of the user-facing
    /// `Display` copy (no version-number jargon for the Everyday User).
    #[error(
        "Your wallet data was created by a newer version of this app. Update to the latest version to open it."
    )]
    WalletDataTooNew { found: i64, max_supported: i64 },

    /// The on-disk wallet database was written under an incompatible storage
    /// layout — the schema migration history diverges from what this build
    /// applies, so the database cannot be opened. Distinct from
    /// [`Self::WalletStorage`] because freeing disk space or restarting never
    /// resolves an incompatible layout, and distinct from
    /// [`Self::WalletDataTooNew`] because the data is not merely from a newer
    /// build — its structure cannot be reconciled at all.
    ///
    /// The migration diagnostic is preserved through the `#[source]` chain for
    /// logs and the `Debug` view; it is kept out of the user-facing `Display`
    /// copy. The copy names only the rebuildable `.sqlite` stores and tells the
    /// user to keep the `secrets` folder: the vault holds imported and
    /// masternode keys that no recovery phrase can re-derive.
    #[error(
        "Your wallet data was saved by an app version that this version cannot open, so it was left unchanged. Your recovery phrases and keys are still stored on this device. First open the app version you used before and write down the recovery phrase of every wallet. Separately, write down each imported private key. Close all Dash Evo Tool windows and command-line sessions. Then move each .sqlite file together with its matching .sqlite-wal and .sqlite-shm files, if present, out of the app data folder, leave the secrets folder where it is, and start this app again."
    )]
    WalletDataIncompatible {
        #[source]
        source: Box<platform_wallet_storage::WalletStorageError>,
    },

    /// A vault passphrase or a Tier-2 object password was longer than the
    /// vault's upstream ceiling.
    ///
    /// Supersedes the class variants that follow ([`Self::SecretStore`],
    /// [`Self::WalletSeedStorage`], [`Self::SecretSeam`],
    /// [`Self::IdentityKeyVault`]) for this one cause: their copy points at
    /// disk space and restarting, which would leave the only self-service
    /// fix — shorten the password — undiscoverable. [`vault_error`] does the
    /// routing, so every path into the vault reports it identically.
    ///
    /// The ceiling is enforced on unseal as well as on enrol, so this can
    /// surface when *reading* a secret, not only when setting a password.
    ///
    /// `max` repeats the ceiling already carried by `source` because an
    /// `#[error(...)]` template cannot reach into a source's fields.
    #[error(
        "This password is too long for this version of the app. If it already protects saved keys, reopen them with the previous version and change the password. Otherwise, choose a shorter password and try again."
    )]
    PassphraseTooLong {
        max: usize,
        #[source]
        source: Box<platform_wallet_storage::secrets::SecretStoreError>,
    },

    /// The encrypted secret store could not be opened, read, or written.
    /// Imported single-key material lives here; HD-wallet seeds are
    /// surfaced through [`Self::WalletSeedStorage`] for a clearer
    /// banner copy.
    ///
    /// The copy avoids guessing a single cause (the failure can be a held
    /// file lock, a passphrase mismatch, or corrupt data — not disk space):
    /// it points at the one self-service fix that resolves the common
    /// "another copy is already running" lock case. A legacy passphrase vault
    /// (`SecretStoreError::WrongPassphrase`) does not use this generic copy: on
    /// the GUI boot path it is intercepted and routed to a passphrase prompt
    /// (see [`Self::is_secret_store_wrong_passphrase`]), and the headless/CLI
    /// context init surfaces it with its own passphrase-specific message — so
    /// this text is shown only for the remaining (non-passphrase) failures.
    #[error(
        "Your saved keys could not be opened. Make sure no other copy of Dash Evo Tool is running, then open the app again."
    )]
    SecretStore {
        #[source]
        source: Box<platform_wallet_storage::secrets::SecretStoreError>,
    },

    /// The encrypted seed vault could not be read or written. Distinct
    /// from [`Self::SecretStore`] so the banner can speak about "your
    /// wallet" rather than imported keys. Backed by the same upstream
    /// `SecretStore` file vault.
    #[error(
        "Could not access your wallet. Check available disk space and restart the application."
    )]
    WalletSeedStorage {
        #[source]
        source: Box<platform_wallet_storage::secrets::SecretStoreError>,
    },

    /// The secret seam (the single chokepoint that stores/loads raw wallet
    /// secret bytes) could not write to or read from the upstream vault. The
    /// low-level wrap shared by all three secret classes; class views may
    /// surface their own flavored variants for banner copy.
    #[error(
        "Could not access your wallet's secure storage. Check available disk space and restart the application."
    )]
    SecretSeam {
        #[source]
        source: Box<platform_wallet_storage::secrets::SecretStoreError>,
    },

    /// A wallet secret's storage label was found in neither its raw form nor
    /// any legacy form — the secret is gone. A loud, typed funds-safety signal
    /// (never a silent miss that would drop a key). The user must restore the
    /// wallet from its recovery phrase or re-import the key.
    #[error(
        "This wallet's secret could not be found on this device. Import the wallet again from its recovery phrase, on the same network, to keep using it. If you updated from an earlier version of Dash Evo Tool, you can instead use Restore from Previous Version in Settings."
    )]
    SecretSeamMissing,

    /// "Restore from Previous Version" could not open or read the earlier
    /// version's database. Nothing was changed.
    #[error(
        "Data saved by the earlier version could not be read. Nothing was changed. Restart Dash Evo Tool and try again."
    )]
    LegacyRestoreFailed {
        #[source]
        source: Box<crate::backend_task::migration::MigrationError>,
    },

    /// Signing with an identity key failed because the wallet the key is
    /// derived from has no secret on this device. Recognised from the DET
    /// signer's [`SigningKeyUnavailableCause::WalletSecretMissing`] marker; the
    /// signer's full text (identity, key, wallet) stays in the source chain.
    #[error(
        "This identity's key comes from a wallet that is not on this device, so nothing was signed. Import that wallet again from its recovery phrase, on the same network. If you updated from an earlier version of Dash Evo Tool, you can instead use Restore from Previous Version in Settings."
    )]
    IdentitySigningWalletSecretMissing {
        #[source]
        source_error: Box<SdkError>,
    },

    /// Signing with an identity key failed because the wallet it is derived
    /// from is locked.
    #[error(
        "The wallet holding this identity's key is locked, so nothing was signed. Unlock the wallet and try again."
    )]
    IdentitySigningWalletLocked {
        #[source]
        source_error: Box<SdkError>,
    },

    /// Signing with an identity key stopped because the user dismissed its
    /// password prompt.
    #[error(
        "You closed the password prompt, so nothing was signed or changed. Try the action again when you're ready."
    )]
    IdentitySigningPasswordDeclined {
        #[source]
        source_error: Box<SdkError>,
    },

    /// Signing with an identity key needs a password, but no interactive
    /// prompt is available (headless / MCP).
    #[error(
        "This identity's key is protected by a password, which can only be entered in the app window. Open Dash Evo Tool and run this action there."
    )]
    IdentitySigningPasswordUnavailable {
        #[source]
        source_error: Box<SdkError>,
    },

    /// Signing with an identity key failed because the key's private half is
    /// missing from this device's secure storage.
    #[error(
        "This identity's signing key could not be found on this device, so nothing was signed. Add the identity's private key again, then retry."
    )]
    IdentitySigningKeyMissing {
        #[source]
        source_error: Box<SdkError>,
    },

    /// Signing with an identity key failed for any other reason the DET
    /// signer reports (see [`SigningKeyUnavailableCause::Other`]).
    #[error(
        "This identity's signing key could not be used on this device, so nothing was signed. Import the wallet or key again and retry."
    )]
    IdentitySigningFailed {
        #[source]
        source_error: Box<SdkError>,
    },

    /// An identity private key could not be stored in or read from the secret
    /// vault through the seam. Distinct from [`Self::SecretSeam`] so the banner
    /// can speak about identity keys specifically.
    #[error(
        "Could not access this identity's signing key. Check available disk space and restart the application."
    )]
    IdentityKeyVault {
        #[source]
        source: Box<platform_wallet_storage::secrets::SecretStoreError>,
    },

    /// An identity private key was expected in the vault but is absent — the
    /// stored identity references a key whose bytes are gone. Loud and typed
    /// so a sign attempt fails observably rather than silently.
    #[error(
        "This identity's signing key could not be found on this device. Re-import the identity to keep signing with it."
    )]
    IdentityKeyMissing,

    /// More than one of an identity's key lists publishes the key, so nothing
    /// may guess which list the private half belongs to. A stale local record
    /// is the usual cause. Surfaces on Key Info's paste path and its Show/Sign
    /// path alike, so the remedy presumes neither. Fieldless: no upstream
    /// error and, by design, never any secret.
    #[error(
        "This key appears on more than one of this identity's key lists, so where it belongs is unclear. Refresh this identity and open this key again."
    )]
    IdentityKeyPlacementAmbiguous,

    /// None of an identity's key lists publishes the key, and nothing is held
    /// for it either, so there is no store to file it under or read it from.
    /// Surfaces on Key Info's paste path and its Show/Sign path alike, so the
    /// remedy presumes neither. Fieldless: no upstream error and, by design,
    /// never any secret.
    #[error(
        "This key is not on any of this identity's key lists. Refresh this identity and open this key again; if it still does not appear, it belongs to a different identity."
    )]
    IdentityKeyNotOnIdentityRecord,

    /// The `(placement, key id)` slot a write would take is already held by a
    /// *different* key. The voter and main id spaces overlap, so two keys can
    /// share an id; the write is refused because the occupant's private half is
    /// frequently the only copy in existence. The remedy is removing that
    /// locally saved half — a refresh updates published keys but evicts no
    /// local private half. Fieldless: no upstream error and, by design, never
    /// any secret.
    #[error(
        "A different key of this identity is already saved on this device under the number this key would use. Open that key in this identity's key list, remove its saved private key from this device, then try again."
    )]
    IdentityKeySlotOccupied,

    /// A wallet-derived key was requested for an identity with no single,
    /// unambiguous wallet path on this device (loaded by id, masternode or
    /// evonode identity, or keys spanning several wallets). Fieldless: no
    /// upstream error.
    #[error(
        "A single matching wallet could not be identified on this device. Turn off Create from wallet and enter a private key instead."
    )]
    DerivedKeyWalletRequired,

    /// A wallet-derived key was requested for a key type the canonical ECDSA
    /// identity-authentication path cannot produce (see
    /// [`is_derivable_key_type`](crate::model::derived_identity_key::is_derivable_key_type)).
    /// Fieldless: no upstream error.
    #[error(
        "This key type cannot be created from a wallet. Choose ECDSA_SECP256K1 or ECDSA_HASH160 as the key type, or enter a private key instead."
    )]
    DerivedKeyTypeUnsupported,

    /// The selected wallet key slot cannot take a new key: it is outside the
    /// seed-recovery window, already used by a key saved for this identity
    /// (including disabled keys and secp256k1/HASH160 equivalents), or its key
    /// is already on the identity's freshly fetched network record — for
    /// example added on another device. Nothing was broadcast. Fieldless: no
    /// upstream error.
    #[error(
        "This wallet key slot cannot take a new key. It is already used by a key on this identity, possibly one added on another device, or it is outside the range this wallet can recover. Choose a different slot and add the key again."
    )]
    DerivedKeyIndexUnavailable,

    /// The identity's network record gained a key since the Add Key screen
    /// loaded it, so the new wallet key would get a different key id than the
    /// one its slot was chosen against. Nothing was broadcast. The screen
    /// reloads the identity and selects the slot again. Fieldless: no
    /// upstream error.
    #[error(
        "This identity changed on the network since you opened this screen, possibly because a key was added on another device. Check the selected wallet key slot and add the key again."
    )]
    DerivedKeyIdChanged,

    /// The public key cached for the selected wallet key slot does not match
    /// the key the wallet's recovery phrase derives there (a stale, corrupt or
    /// tampered cache entry). Checked before broadcast because a HASH160 key
    /// carries no proof of possession: registering the cached value could put
    /// a key on-chain that the wallet cannot sign for. The cache entry is
    /// repaired before this is returned, so adding again uses the verified
    /// key. Nothing was broadcast. Fieldless: no upstream error.
    #[error(
        "The key from your wallet could not be confirmed, so nothing was added to your identity. Add the key again."
    )]
    DerivedKeySeedMismatch,

    /// An identity private key was found in the vault but its bytes are not a
    /// usable signing key (vault corruption or a truncated write). Distinct
    /// from [`Self::IdentityKeyMissing`] (genuinely absent) so the user gets
    /// the right next step. Fieldless: the callsite logs the typed detail; no
    /// secret or raw error string is stored here.
    #[error(
        "This identity's signing key is stored but unreadable on this device. Re-import the identity to refresh it."
    )]
    IdentityKeyMalformed,

    /// The private key stored at a placement does not derive the public key the
    /// identity records there — the vault and the stored key map disagree about
    /// which key that slot holds. Distinct from [`Self::IdentityKeyMalformed`]
    /// (bytes present but unusable) and [`Self::IdentityKeyMissing`] (nothing
    /// there at all): these bytes are a perfectly usable key, just not this one,
    /// so signing with them would produce a signature no verifier attributes to
    /// this identity. Fieldless: the callsite logs the placement; no key
    /// material or raw error string is stored here.
    #[error(
        "This identity's signing key does not match the key it is saved for on this device. Re-import the identity to refresh its keys."
    )]
    IdentityKeyMismatch,

    /// The password supplied for a password-protected identity key does not
    /// unseal it. The just-in-time chokepoint catches this inside its re-ask
    /// loop and re-prompts; it surfaces to the UI when removing protection with
    /// the wrong password. No upstream error is preserved — the authenticated-
    /// decryption failure carries no useful diagnostic and leaks no oracle.
    #[error("That password is not correct. Try again.")]
    IdentityKeyPassphraseIncorrect,

    /// Import would replace different private material already saved at the same placement.
    #[error("A different private key is already saved for this identity. Check the keys you are importing and try again.")]
    IdentityImportKeyConflict,

    /// An unpublished import retained protected keys that need the original import password.
    #[error("This import has password-protected keys saved from an earlier attempt. Retry the import with the password you chose for that attempt.")]
    IdentityImportPasswordRequired,

    /// A keyless (unprotected) write was refused over a password-protected
    /// identity key, which would have silently stripped its protection. Raised
    /// by the protection-aware store guard so adding or changing a key on a
    /// protected identity cannot quietly downgrade it. Fieldless: the callsite
    /// logs the typed detail; no secret or raw error string is stored here.
    #[error(
        "This identity's keys are password-protected, so this change cannot be saved without that password. Remove the password protection from this identity, make your change, then add the protection again."
    )]
    IdentityKeyProtectionDowngrade,

    /// A wallet refresh of an identity (discovery or "load from wallet") was
    /// refused because only some of its keys are password-protected: the
    /// stored record still holds unprotected keys next to protected ones, and
    /// saving them again without that password would strip the protection.
    /// [`Self::IdentityKeyProtectionDowngrade`] phrased for a refresh the user
    /// did not start as a change. Removing the protection lets the next save
    /// move the unprotected keys into the vault; protecting again seals all
    /// of them. Carries the identity id (data, not a message) because the
    /// automatic refresh reports it with no screen naming the identity; no
    /// secret or raw error string is stored here.
    #[error(
        "Identity {identity_id} could not be updated from your wallet because only some of its keys are password-protected. Remove the password protection from this identity, load it from your wallet again, then add the protection again."
    )]
    IdentityRefreshBlockedByPartialProtection {
        identity_id: dash_sdk::platform::Identifier,
    },

    /// A new key was accepted onto the identity ON-CHAIN, but saving it on this
    /// device afterward failed — any post-broadcast step: the roster or record
    /// read, an occupied slot, the vault seal or write, the record write, or a
    /// protection-downgrade refusal. The on-chain broadcast and the local
    /// persist cannot be atomic, so this is the unavoidable post-broadcast gap —
    /// surfaced as a loud, typed, actionable error rather than a silent loss.
    /// The add-key screen keeps the private key available to copy. It never
    /// falls back to a keyless write (the protected invariant holds). The
    /// upstream failure is preserved through `#[source]` for logs and the
    /// details panel.
    #[error(
        "The new key was added to your identity on the network, but it could not be saved on this device. Your identity and its existing keys are safe. Copy the new private key now and keep it somewhere safe. Then refresh the identity, open the new key and enter its private key to save it here."
    )]
    IdentityKeyAddedButNotSaved {
        #[source]
        source: Box<TaskError>,
    },

    /// The identity was removed from this device between the add-key broadcast
    /// and the local write. The key is on Platform, but nothing about it is
    /// saved here — deliberately: the user asked for this identity's keys to be
    /// destroyed, and the new key is one of them. Sealing it anyway would leave
    /// private key material on a device that reports it holds none, referenced
    /// by no record and reachable by no cleanup.
    ///
    /// The private key may have been generated on the add-key screen and exist
    /// nowhere else, so that screen keeps it available to copy.
    #[error(
        "The new key was added to your identity on the network, but this identity was removed from this device before the key could be saved here. Copy the new private key now and keep it somewhere safe. To use this key here, load the identity again with that private key."
    )]
    IdentityKeyAddedButIdentityUnloaded,

    /// [`Self::IdentityKeyAddedButNotSaved`] when the save was refused by the
    /// identity's password protection (a protection-downgrade refusal): the
    /// generic "enter its private key" remedy would be refused the same way,
    /// so the message adds the protection step. Fieldless: the cause is fully
    /// named by the variant and the upstream refusal carries no diagnostic.
    #[error(
        "The new key was added to your identity on the network, but this identity's password protection kept it from being saved on this device. Your identity and its existing keys are safe. Copy the new private key now and keep it somewhere safe. To save it here, remove the password protection from this identity, refresh the identity, open the new key and enter its private key, then add the protection again."
    )]
    IdentityKeyAddedButNotSavedWhileProtected,

    /// [`Self::IdentityKeyAddedButNotSaved`] when a different key already held
    /// the new key's local slot: the generic "enter its private key" remedy
    /// would hit the same occupied slot, so the message adds removing the
    /// other key's saved private half (listed on the identity's Keys screen).
    /// Fieldless, like [`Self::IdentityKeySlotOccupied`].
    #[error(
        "The new key was added to your identity on the network, but a different key is already saved on this device under the number the new key uses. Your identity and its existing keys are safe. Copy the new private key now and keep it somewhere safe. Open the other key in this identity's key list and remove its saved private key from this device. Then refresh the identity, open the new key and enter its private key."
    )]
    IdentityKeyAddedButSlotOccupied,

    /// [`Self::IdentityKeyAddedButNotSaved`] for a wallet-derived key. No
    /// private key exists to copy — the wallet derives it again — so the
    /// message must not ask for one.
    #[error(
        "The new key was added to your identity on the network, but it could not be saved on this device. Your identity and its existing keys are safe. The key was created from your wallet, so there is nothing to copy. To save it here, load this identity from your wallet again."
    )]
    DerivedIdentityKeyAddedButNotSaved {
        #[source]
        source: Box<TaskError>,
    },

    /// [`Self::IdentityKeyAddedButIdentityUnloaded`] for a wallet-derived key:
    /// nothing was saved, and no private key exists to copy.
    #[error(
        "The new key was added to your identity on the network, but this identity was removed from this device before the key could be saved here. The key was created from your wallet, so there is nothing to copy. To use this identity here, load it from your wallet again."
    )]
    DerivedIdentityKeyAddedButIdentityUnloaded,

    /// Resident plaintext remains after startup migration was skipped or failed.
    /// Protection must refuse it; storage preparation retries write failures,
    /// while already-protected identities require explicit key recovery.
    #[error(
        "Some of this identity's keys are not fully protected yet. \
        Close and reopen the application, then try protecting this identity again."
    )]
    IdentityKeyProtectionIncomplete,

    /// Legacy encrypted keys cannot be converted by startup migration.
    /// Reloading from recovery material is required; restarting cannot repair them.
    #[error(
        "Some of this identity's keys are saved in an older format that cannot be protected. \
        Load this identity again using its recovery phrase or private key, then try protecting it."
    )]
    IdentityKeyProtectionLegacyFormat,

    /// A cross-network `det-app.sqlite` sidecar (wallet-metadata or
    /// auth-pubkey-cache) could not be read or written. Both sidecars share
    /// this user message; `sidecar` names which one failed for logs.
    #[error(
        "Could not access wallet details. Check available disk space and restart the application."
    )]
    KvSidecarStorage {
        sidecar: &'static str,
        #[source]
        source: Box<crate::wallet_backend::KvAdapterError>,
    },

    /// The DET-owned identity-metadata sidecar (the password hint and prompt
    /// copy for an identity whose keys are password-protected) could not be
    /// read or written. Lives in the same cross-network `det-app.sqlite` k/v
    /// file as [`Self::KvSidecarStorage`]; the sidecar is cosmetic (it never
    /// gates whether a password is required — the vault scheme does), so a
    /// failure here only costs the hint, and the user hint is the same calm
    /// disk-space prompt.
    #[error(
        "Could not access identity details. Check available disk space and restart the application."
    )]
    IdentityMetaStorage {
        #[source]
        source: Box<crate::wallet_backend::KvAdapterError>,
    },

    /// A masternode-voting preference (saved node set, last Masternodes
    /// segment) could not be read or written in the app k/v store. Only the
    /// convenience preference is lost; voting itself is unaffected.
    #[error(
        "Could not save your voting preferences. Check available disk space and try again."
    )]
    VotingPreferenceStorage {
        #[source]
        source: Box<crate::wallet_backend::KvAdapterError>,
    },

    /// The DET avatar image cache could not be read or written.
    /// Lives in the same cross-network `det-app.sqlite` k/v file as
    /// [`Self::KvSidecarStorage`]; a failure here only costs the offline
    /// avatar cache (the image re-fetches from the network), so the user hint
    /// is the same calm disk-space prompt.
    #[error(
        "Could not save the contact picture for offline use. Check available disk space and try again."
    )]
    AvatarCacheStorage {
        #[source]
        source: Box<crate::wallet_backend::KvAdapterError>,
    },

    /// The DET contact-profile cache (a contact's display name, DPNS username,
    /// avatar URL, and bio, kept for offline viewing) could not be read or
    /// written. Lives in the same cross-network `det-app.sqlite` k/v file as
    /// [`Self::AvatarCacheStorage`]; a failure here only costs the offline
    /// contact card (the profile re-fetches from the network), so the user hint
    /// is the same calm disk-space prompt.
    #[error(
        "Could not save the contact details for offline use. Check available disk space and try again."
    )]
    ContactProfileCacheStorage {
        #[source]
        source: Box<crate::wallet_backend::KvAdapterError>,
    },

    /// A WIF-encoded private key supplied by the user could not be parsed.
    /// Wrapped distinctly from [`Self::SecretStore`] so the user sees an
    /// input-shape hint rather than a storage diagnostic.
    #[error("This does not look like a valid private key. Check the characters and try again.")]
    InvalidWif {
        #[source]
        source: Box<dash_sdk::dpp::dashcore::key::Error>,
    },

    /// The user supplied an uncompressed-format WIF. Imported keys are
    /// rebuilt in compressed form on every launch, so storing an
    /// uncompressed key would make its address change after a restart.
    /// Rejected at import so the displayed address always stays stable.
    #[error(
        "This private key uses an older uncompressed format that is not supported. Re-export the key in compressed format and import it again."
    )]
    UncompressedWifUnsupported,

    /// The single-key metadata sidecar (alias / network / address index)
    /// could not be read or written. Backed by the cross-network
    /// `det-app.sqlite` k/v file the wallet-meta sidecar also uses;
    /// distinct variant so the banner copy can speak about "imported
    /// keys" rather than "wallet details".
    #[error(
        "Could not access your imported keys. Check available disk space and restart the application."
    )]
    SingleKeyMetaStorage {
        #[source]
        source: Box<crate::wallet_backend::KvAdapterError>,
    },

    /// The caller asked the single-key signer for an address that is not
    /// in the secret store. Either it was never imported, or it was
    /// forgotten between the lookup and the sign attempt.
    #[error(
        "This imported key is no longer available. Import the key again to keep using this address."
    )]
    ImportedKeyNotFound,

    /// An add-only import found both this key's secret and its details already
    /// stored, and left them untouched.
    #[error("This key is already imported. Pick it from your wallet list to use it.")]
    ImportedKeyAlreadyStored,

    /// Application settings could not be saved to the app k/v store.
    #[error("Could not save your preferences. Check available disk space and try again.")]
    AppSettingsWrite {
        #[source]
        source: crate::wallet_backend::KvAdapterError,
    },

    /// The startup check could not read schedules from the previous version.
    #[error("Your previous scheduled votes could not be checked. Restart the app and try again.")]
    LegacyScheduledVotesRead {
        #[source]
        source: rusqlite::Error,
    },

    /// The startup check could not read the retired schedule queue an earlier
    /// pre-release build left behind.
    #[error("Your previous scheduled votes could not be checked. Restart the app and try again.")]
    RetiredScheduledVotesRead {
        #[source]
        source: crate::wallet_backend::KvAdapterError,
    },

    /// A scheduled vote failed inside the otherwise successful per-voter result payload.
    #[error("The scheduled vote was not accepted. Wait a moment and try again.")]
    ScheduledVoteRejected {
        #[source]
        source: std::sync::Arc<TaskError>,
    },

    /// Every configured DAPI address was exhausted while casting a scheduled vote.
    #[error("{DAPI_ENDPOINTS_EXHAUSTED_MESSAGE}")]
    ScheduledVoteAllAddressesExhausted {
        #[source]
        source: std::sync::Arc<TaskError>,
    },

    /// The scheduled-vote call returned no per-voter verdict.
    #[error("The scheduled vote result could not be confirmed. Wait a moment and try again.")]
    ScheduledVoteResultUnavailable,

    /// A periodic or post-migration scheduled-vote sweep failed. The network is
    /// structured context for the app's per-network retry bookkeeping.
    #[error("Scheduled votes could not be checked. Wait a moment and try again.")]
    ScheduledVoteSweepFailed {
        network: Network,
        #[source]
        source: Box<TaskError>,
    },

    /// Every configured DAPI address was exhausted during a scheduled-vote sweep.
    #[error("{DAPI_ENDPOINTS_EXHAUSTED_MESSAGE}")]
    ScheduledVoteSweepAllAddressesExhausted {
        network: Network,
        #[source]
        source: Box<TaskError>,
    },

    /// A user deletion could not be recorded for a pending identity migration.
    #[error("This identity could not be removed yet. Wait a moment and try again.")]
    IdentityDeletionMigrationRecord {
        #[source]
        source: std::sync::Arc<crate::backend_task::migration::MigrationError>,
    },

    /// An identity top-up history record could not be persisted to the
    /// per-network wallet k/v store.
    #[error("Could not save your top-up history. Check available disk space and try again.")]
    TopUpHistoryStorage {
        #[source]
        source: crate::wallet_backend::KvAdapterError,
    },

    /// A user-registered contract entry could not be read or written in
    /// the per-network wallet k/v store.
    #[error("Could not access your saved contracts. Check available disk space and try again.")]
    ContractStorage {
        #[source]
        source: crate::wallet_backend::KvAdapterError,
    },

    /// A serialized [`DataContract`](dash_sdk::platform::DataContract) blob
    /// could not be round-tripped through the local cache.
    #[error("Saved contract data is unreadable. Refresh the screen to fetch it again.")]
    ContractEncoding {
        #[source]
        source: Box<dash_sdk::dpp::ProtocolError>,
    },

    /// A DPNS contest record could not be read or written in the
    /// per-network wallet k/v store.
    #[error("Could not access your name contest data. Check available disk space and try again.")]
    ContestStorage {
        #[source]
        source: crate::wallet_backend::KvAdapterError,
    },

    /// A DPNS vote operation or current-vote snapshot could not be persisted.
    #[error(
        "Could not save voting progress. Check available disk space and try again."
    )]
    DpnsVoteOperationStorage {
        #[source]
        source: crate::wallet_backend::KvAdapterError,
    },

    /// An indexed journal row could not be decoded, so unresolved target locks
    /// cannot be reconstructed safely.
    #[error(
        "Saved voting progress is unreadable. Restart the app and try loading your votes again."
    )]
    DpnsVoteOperationUnreadable {
        #[source]
        source: crate::wallet_backend::KvAdapterError,
    },

    /// An operation index referenced a missing row, so target locks are unknown.
    #[error(
        "Saved voting progress is incomplete. Restart the app and try loading your votes again."
    )]
    DpnsVoteOperationRecordMissing,

    /// A non-terminal operation was found under a different network namespace.
    #[error(
        "Saved voting progress belongs to another network. Switch back to that network or resolve the pending vote there."
    )]
    DpnsVoteJournalNetworkMismatch,

    /// The bounded in-process vote coordinator was shut down unexpectedly.
    #[error("Voting is stopping. Wait for the app to finish closing, then open it and try again.")]
    DpnsVoteCoordinatorUnavailable,

    /// Another unresolved operation already owns this exact node and contest.
    #[error(
        "This node's vote for this name is already in progress. Wait for its result or check again."
    )]
    DpnsVoteTargetBusy,

    /// The journal could not advance the exact claimed target into its
    /// ambiguous network phase, so broadcasting must not start.
    #[error(
        "This vote could not be prepared safely. Check its saved status before trying again."
    )]
    DpnsVoteBroadcastPhaseNotMarked,

    /// A cancellation lost the race to execution after the target was claimed.
    #[error(
        "This scheduled vote has already started and can no longer be cancelled. Check its result once it finishes."
    )]
    DpnsScheduledVoteAlreadyStarted,

    /// The schedule changed or started after the edit dialog opened.
    #[error("This scheduled vote has changed or already started. Refresh the schedule and try again.")]
    DpnsScheduledVoteNotEditable,

    /// A requested schedule does not fall inside the remaining voting window.
    #[error("This voting time is outside the available window. Choose a future time before voting ends.")]
    DpnsScheduledVoteInvalidTime,

    /// The requested contender is absent from the current contest.
    #[error("This choice is no longer available. Refresh the contest and choose another option.")]
    DpnsScheduledVoteInvalidChoice,

    /// The original voter has been removed or lacks an eligible voting key.
    #[error("This node is no longer available for voting. Load a node with its voting key and try again.")]
    DpnsScheduledVoteVoterUnavailable,

    /// Current proved state is required to suppress duplicate/no-op votes safely.
    #[error(
        "This node's current vote could not be checked. Refresh vote state before submitting."
    )]
    DpnsCurrentVoteUnavailable,

    /// A newer refresh or confirmation superseded a submission's proved snapshot.
    #[error("Newer voting information is available. Refresh vote state and try again.")]
    DpnsVoteStateChanged,

    /// Fresh preflight discovered a vote change that the operator has not reviewed.
    #[error("This node has voted since your review. Review its current choice and the vote-change warning before submitting again.")]
    DpnsVoteReviewRequired,

    /// Retains the per-voter cause of a strict current-vote preflight failure.
    #[error("This node's current vote could not be checked. Refresh vote state before submitting.")]
    DpnsVotePreflightFailed {
        #[source]
        source: std::sync::Arc<TaskError>,
    },

    /// A local identity record could not be read or written in the
    /// per-network wallet k/v store.
    #[error("Could not access your saved identities. Check available disk space and try again.")]
    IdentityStorage {
        #[source]
        source: crate::wallet_backend::KvAdapterError,
    },

    /// A stored [`QualifiedIdentity`](crate::model::qualified_identity::QualifiedIdentity)
    /// blob could not be decoded. Private keys and balance state are at stake,
    /// so this is surfaced rather than silently skipped.
    #[error("A saved identity is unreadable. Reload the identity to refresh its data.")]
    IdentityEncoding {
        #[source]
        source: bincode::error::DecodeError,
    },

    /// The stored balances of the user's identities could not be read for a
    /// wallet picker, which then leaves identity balances out of its totals.
    #[error(
        "Could not read the balances of your identities, so the wallet totals here do not include them. Reopen this screen to try again."
    )]
    IdentityBalancesUnavailable {
        #[source]
        source: Box<TaskError>,
    },

    /// A token registry or balance record could not be read or written in
    /// the per-network wallet k/v store.
    #[error("Could not access your saved tokens. Check available disk space and try again.")]
    TokenStorage {
        #[source]
        source: crate::wallet_backend::KvAdapterError,
    },

    /// A serialized token configuration blob could not be decoded.
    #[error("Saved token data is unreadable. Refresh the token list to fetch it again.")]
    TokenConfigEncoding {
        #[source]
        source: bincode::error::DecodeError,
    },

    /// A token configuration could not be serialized for local storage.
    #[error("Could not save token data. Check available disk space and try again.")]
    TokenConfigSerialization {
        #[source]
        source: bincode::error::EncodeError,
    },

    /// A per-wallet platform-address-info or sync-cursor entry could not be
    /// read or written in the per-wallet k/v store.
    #[error(
        "Could not access your saved Platform address details. Check available disk space and try again."
    )]
    PlatformAddressStorage {
        #[source]
        source: crate::wallet_backend::KvAdapterError,
    },

    /// A DashPay sidecar overlay entry (blocked / rejected marker, DET-local
    /// timestamps) could not be read or written in the per-network k/v store.
    /// The platform-side document succeeded — only the local annotation that
    /// keeps the UI honest about it failed.
    #[error(
        "Could not save your DashPay update locally. The change reached the network — try refreshing in a moment, or try again if it stays out of sync."
    )]
    DashpaySidecarStorage {
        #[source]
        source: crate::wallet_backend::KvAdapterError,
    },

    /// A private contact note exceeds the application's byte limit.
    #[error("This note is too long. Shorten it to save it.")]
    DashPayContactNoteTooLong {
        #[from]
        source: crate::model::dashpay::ContactNoteTooLong,
    },

    /// Contact details could not be encoded within the document size limit.
    #[error("Contact info is too large to save. Try shortening your nickname or note.")]
    DashPayContactInfoEncoding {
        #[source]
        source: Box<platform_wallet::PlatformWalletError>,
    },

    /// An existing contact's encrypted details could not be read safely.
    #[error(
        "Your saved contact details could not be read, so no changes were made. Use a compatible DashPay client, or try again and confirm replacing the saved details when asked."
    )]
    DashPayContactInfoRead {
        #[source]
        source: ContactInfoReadError,
    },

    /// A direct contact-details update failed. The identity/contact envelope
    /// lets screens correlate a delayed failure with the exact pending write.
    #[error("{source}")]
    DashPayContactInfoActionFailed {
        identity_id: Identifier,
        contact_id: Identifier,
        #[source]
        source: Box<TaskError>,
    },

    /// A request-card action failed after the UI disabled that request's paid
    /// action buttons. The request ID lets the screen release only its guard.
    ///
    /// A naming envelope only: it adds the request ID the screen needs and
    /// forwards the underlying failure's own message, which already tells the
    /// user what went wrong and what to do about it.
    #[error("{source}")]
    DashPayContactRequestActionFailed {
        request_id: Identifier,
        #[source]
        source: Box<TaskError>,
    },

    /// A second UI surface dispatched the same paid request action while its
    /// first backend execution still owns the app-scoped claim.
    #[error("This contact request action is already running. Wait for it to finish.")]
    DashPayContactRequestActionInProgress,

    /// Chain sync could not be started.
    #[error(
        "Could not start wallet sync. Please check your connection and restart the application."
    )]
    WalletSyncStartFailed {
        #[source]
        source: Box<platform_wallet::error::PlatformWalletError>,
    },

    /// A wallet just registered with the SPV backend produced an address
    /// signature that does not match the saved wallet's. The wallet was
    /// rejected rather than watched, so funds are never routed to the wrong
    /// place. This is a defensive fund-safety gate that should not occur in
    /// normal use — the wallet was registered from its own seed.
    #[error(
        "This wallet could not be safely linked to your saved wallet, so it was not activated. Remove and re-import it from its recovery phrase."
    )]
    WalletRegistrationXpubMismatch,

    /// A caller joined an in-flight upstream wallet registration that failed.
    /// The shared source is the exact typed result produced by the one leader,
    /// so every caller in that flight observes the same failure.
    #[error(transparent)]
    WalletRegistrationFlightFailed {
        source: std::sync::Arc<TaskError>,
    },

    /// A stored wallet seed could not be decrypted (wrong password or
    /// corrupted seed store).
    #[error(
        "Could not unlock a saved wallet. Re-enter your password; if it persists, restore the wallet from its recovery phrase."
    )]
    WalletSeedDecryptFailed,

    /// The upgrade-backup retention setting could not be read, so no backup was
    /// deleted.
    #[error(
        "Your backup retention setting could not be read, so no old upgrade backups were deleted. Open Settings, choose a backup retention setting and save it."
    )]
    BackupRetentionRead {
        #[source]
        source: crate::wallet_backend::KvAdapterError,
    },

    /// Expired upgrade backups could not all be deleted.
    #[error(
        "Some old upgrade backups could not be deleted. The app tries again the next time it opens your wallet data."
    )]
    UpgradeBackupCleanup {
        #[source]
        source: std::io::Error,
    },

    /// The app may not write to its data folder: missing permissions or a
    /// read-only disk. Distinct from [`Self::FileSystem`] because freeing disk
    /// space or restarting never fixes it.
    #[error("{DATA_FOLDER_ACCESS_DENIED}")]
    DataFolderAccessDenied {
        #[source]
        source: crate::boot::PrepareEnvironmentError,
    },

    /// The app data folder's location could not be determined: the account
    /// has no home folder.
    #[error(
        "Dash Evo Tool could not find a place for its data because your user account has no home folder. Sign in with an account that has one, or set DASH_EVO_DATA_DIR to a folder you can change, then start the application again."
    )]
    DataFolderNotFound {
        #[source]
        source: crate::boot::PrepareEnvironmentError,
    },

    /// A file or link occupies the app data folder's place.
    #[error(
        "The app data location {path} is a file or a link, not a folder. Move or rename it, then start the application again.",
        path = .path.display()
    )]
    DataFolderNotADirectory {
        path: std::path::PathBuf,
        #[source]
        source: crate::boot::PrepareEnvironmentError,
    },

    /// The disk holding the app data folder is full.
    #[error(
        "There is not enough free disk space for the app data. Free up some space, then start the application again."
    )]
    DataFolderDiskFull {
        #[source]
        source: crate::boot::PrepareEnvironmentError,
    },

    /// The app data folder or its settings file at `path` could not be
    /// prepared for another reason; `source` names the step.
    #[error(
        "Dash Evo Tool could not prepare its data at {path}. Check that this location exists and that you can change it, then start the application again.",
        path = .path.display()
    )]
    DataFolderSetupFailed {
        path: std::path::PathBuf,
        #[source]
        source: crate::boot::PrepareEnvironmentError,
    },

    /// The app may not open or write its database in the data folder: same
    /// cause and advice as [`Self::DataFolderAccessDenied`], seen by SQLite.
    #[error("{DATA_FOLDER_ACCESS_DENIED}")]
    DatabaseAccessDenied {
        #[source]
        source: rusqlite::Error,
    },

    /// The seed vault in the data folder may not be opened or written: same
    /// cause and advice as [`Self::DataFolderAccessDenied`].
    #[error("{DATA_FOLDER_ACCESS_DENIED}")]
    SecretStoreAccessDenied {
        #[source]
        source: Box<platform_wallet_storage::secrets::SecretStoreError>,
    },

    /// The wallet storage lock in the data folder may not be opened: same
    /// cause and advice as [`Self::DataFolderAccessDenied`].
    #[error("{DATA_FOLDER_ACCESS_DENIED}")]
    WalletStorageLockAccessDenied {
        #[source]
        source: std::io::Error,
    },

    /// A local filesystem operation failed (e.g. creating a data directory).
    #[error(
        "Could not access local files. Check available disk space and restart the application."
    )]
    FileSystem {
        #[source]
        source: std::io::Error,
    },

    /// DashPay domain errors.
    #[error(transparent)]
    DashPay(#[from] crate::backend_task::dashpay::errors::DashPayError),

    /// Configuration errors.
    #[error(transparent)]
    Config(#[from] crate::config::ConfigError),

    /// GroveSTARK prover errors.
    #[error("Could not verify platform data. Please retry.")]
    GroveStark(#[from] crate::backend_task::grovestark::GroveSTARKError),

    /// Wallet errors.
    #[error(transparent)]
    Wallet(#[from] crate::database::WalletError),

    /// A local database operation failed.
    #[error("Could not access local data. Check available disk space and restart the application.")]
    Database {
        #[from]
        source: rusqlite::Error,
    },

    /// Tokio task join errors. Held redacted: a raw `JoinError` repeats the
    /// task's panic message in its `Debug` and `Display`.
    #[error("An internal operation failed unexpectedly. Please restart the application.")]
    JoinError(#[source] BackendTaskJoinError),

    /// A backend task panicked or was cancelled before returning a result.
    #[error("The requested action stopped before it finished. Please try again. If it keeps stopping, restart the app.")]
    BackendTaskFailed {
        #[source]
        source: BackendTaskJoinError,
    },

    /// A caught task panic. The payload is kept out of this error, whose
    /// `Debug` reaches the banner's details panel. The process panic hook in
    /// `logging.rs` logs only a literal panic message; a formatted one is
    /// redacted there.
    #[error("The requested action stopped unexpectedly. Check its outcome before trying again.")]
    BackendTaskPanicked,

    /// Later sequential work is not started after an uncertain task outcome.
    #[error("This action was not started because an earlier action stopped. Check the earlier action before trying again.")]
    BackendTaskBatchAborted,

    /// A backend task reached the app after the shutdown admission barrier closed.
    #[error("This action could not start because the app is closing. Reopen the app and try again.")]
    TaskManagerShuttingDown,

    /// A screen's task was dispatched on a network the user has since switched
    /// away from. Ends that screen's wait without delivering the previous
    /// network's result; the original outcome is reported separately.
    #[error("The network changed before this action finished. Run it again on this network.")]
    NetworkSwitchedBeforeResult,

    /// DAPI node discovery or address resolution failed.
    #[error(transparent)]
    DapiDiscovery(#[from] crate::backend_task::dapi_discovery::DapiDiscoveryError),

    /// Core wallet not configured for this wallet on a multi-wallet Core node.
    #[error(
        "Core wallet not configured for this wallet. Go to the Wallets screen and refresh to auto-detect the Core wallet association."
    )]
    CoreWalletNotConfigured,

    /// Dash Core RPC rejected the request due to invalid credentials (HTTP 401).
    #[error("Dash Core rejected your credentials. Check your RPC password in settings.")]
    CoreRpcAuthFailed,

    /// Could not connect to Dash Core at the configured address.
    #[error(
        "Could not connect to Dash Core at {url}. Check that Dash Core is running and your network settings are correct."
    )]
    CoreRpcConnectionFailed {
        url: String,
        #[source]
        source: Option<Box<dashcore_rpc::Error>>,
    },

    /// A Dash Core RPC call failed.
    #[error("Could not communicate with Dash Core. Check that Dash Core is running and retry.")]
    CoreRpc {
        #[source]
        source: dashcore_rpc::Error,
    },

    /// An internal lock was poisoned — another thread panicked while holding it.
    #[error("An internal error occurred. Please restart the application.")]
    LockPoisoned {
        /// Which resource's lock was poisoned (for Debug / logs).
        resource: &'static str,
    },

    /// The requested wallet was not found in the local wallet store.
    #[error("Wallet not found. Please check your wallet list and try again.")]
    WalletNotFound,

    /// The wallet is locked and must be unlocked before this operation can proceed.
    #[error("Wallet is locked. Please unlock your wallet and try again.")]
    WalletLocked,

    /// The requested document could not be found on the platform.
    #[error("The document could not be found. It may have been deleted or the ID is incorrect.")]
    DocumentNotFound,

    /// An asset lock's instant-lock proof has expired before Platform verified it.
    #[error(
        "This transaction cannot be used yet because its verification has expired. \
         The network is still processing earlier blocks. \
         Please wait a few minutes and retry."
    )]
    AssetLockExpired {
        tx_block_height: u32,
        platform_height: u32,
    },

    /// The private key for the asset lock address was not found in the wallet.
    #[error(
        "The address for this transaction could not be found in your wallet. \
         Make sure you are using the correct wallet."
    )]
    AssetLockAddressNotFound,

    /// A state transition was broadcast but proof verification failed; the proof has been logged.
    #[error(
        "The operation could not be fully verified by the platform. The issue has been logged. \
         Please check whether the operation completed and retry if needed."
    )]
    ProofError {
        /// The original SDK error that triggered proof-verification failure.
        #[source]
        source_error: Box<SdkError>,
    },

    /// The requested identity was not found on the platform.
    #[error("Identity not found on the platform. Please check the ID or name and try again.")]
    IdentityNotFound,

    /// No voter identity exists for the selected node and supplied key address.
    #[error("This voting key could not be matched to the selected node. Check that node's voting private key and try again.")]
    MasternodeVotingKeyNotFound,

    /// The node's voter identity holds no enabled voting key for the supplied
    /// key's address, which is what replacing the voting key leaves behind.
    #[error("This voting key is no longer active on the selected node. Enter that node's current voting private key and try again.")]
    MasternodeVotingKeyNotUsable,

    /// An owner-key withdrawal was directed at an address other than the
    /// masternode's registered payout address, which the network does not allow.
    #[error(
        "The owner key can only withdraw to the registered payout address. Use that address, or select the current payout key if you have it and enter a different destination address."
    )]
    OwnerKeyWithdrawalNotAllowed,

    #[error("The registered payout address could not be verified. Check your Dash connection and try again. If you have the current payout key, use it and enter a destination address.")]
    OwnerKeyPayoutUnverified,

    #[error("No usable payout key was found for this owner-key withdrawal. Refresh the masternode and try again. If you have the current payout key, use it and enter a destination address.")]
    OwnerKeyPayoutKeyUnavailable,

    #[error("The owner key would send this withdrawal to an address you may be unable to spend from. Wait for the network upgrade and try again. To withdraw sooner, update your payout address to one with a private key you control. Use that payout key and enter a destination address.")]
    OwnerKeyP2shPayoutMismatch,

    #[error("The current payout address differs from the address in the original registration. If you have the current payout key, import it if needed, then use it and enter a destination address.")]
    OwnerKeyPayoutMismatch,

    #[error("The payout registration could not be loaded. Try again when the Dash network is reachable. If you have the current payout key, use it and enter a destination address.")]
    OwnerKeyPayoutRegistrationFetch {
        #[source]
        source: Box<SdkError>,
    },

    /// No active key this app can sign with was available for the withdrawal —
    /// the chosen key may have been disabled, or no suitable transfer key is
    /// loaded for this identity.
    #[error(
        "This withdrawal can't be signed because no active transfer key for this identity is available in this app. Load an active transfer key for this identity and try again."
    )]
    NoUsableWithdrawalKey,

    #[error(
        "This key has a spending limit or an expiry date, so it cannot create or update contracts. Choose a key without either restriction."
    )]
    ContractSigningKeyHasLimits,

    #[error("The network's signing rules are not confirmed yet. Wait for the connection to refresh and try again.")]
    ContractSigningProtocolUnconfirmed,

    #[error("This key is disabled, expired or restricted to another action. Choose an active key allowed to sign this contract and try again.")]
    ContractSigningKeyUnavailable,

    /// No active key this app can sign with was available for a masternode or
    /// evonode withdrawal, which may be signed with the payout (transfer) key
    /// or, failing that, the owner key — the chosen key may have been disabled,
    /// or neither is loaded for this identity. See
    /// [`TaskError::no_usable_withdrawal_key`].
    #[error(
        "This withdrawal can't be signed because no active payout or owner key for this identity is available in this app. Load an active payout or owner key for this identity and try again."
    )]
    NoUsableNodeWithdrawalKey,

    /// No active key this app can sign with was available for the transfer —
    /// the chosen key may have been disabled, or no transfer key is loaded for
    /// this identity.
    #[error(
        "This transfer can't be signed because no active transfer key for this identity is available in this app. Load an active transfer key for this identity and try again."
    )]
    NoUsableTransferKey,

    /// Timed out waiting for transaction confirmation.
    #[error(
        "The transaction was not confirmed within the expected time. Please check your network connection and retry."
    )]
    ConfirmationTimeout,

    /// Duplicate identity public key — this key's hash is already registered and
    /// the key is marked as unique, so it cannot be reused.
    #[error(
        "This public key must be unique but is already registered on the platform. Try a different key."
    )]
    DuplicateIdentityPublicKey {
        /// The original SDK error returned by the broadcast API.
        #[source]
        source_error: Box<SdkError>,
    },

    /// Duplicate identity public key ID — the key ID is already used by another
    /// key on this identity.
    #[error("This key ID is already used by another key on this identity. Try a different key.")]
    DuplicateIdentityPublicKeyId {
        /// The original SDK error returned by the broadcast API.
        #[source]
        source_error: Box<SdkError>,
    },

    /// Identity public key conflicts with an existing key's unique contract bounds.
    #[error(
        "This key conflicts with an existing key bound to contract {contract_id}. Use a different key or purpose."
    )]
    IdentityPublicKeyContractBoundsConflict {
        contract_id: String,
        /// The original SDK error returned by the broadcast API.
        #[source]
        source_error: Box<SdkError>,
    },

    /// The identity could not be found in the local wallet database.
    #[error(
        "This identity could not be found in your local wallet. Try refreshing your identities list."
    )]
    IdentityNotFoundLocally,

    /// The identity and its private keys are gone, but at least one optional
    /// owner-scoped sidecar could not be removed.
    #[error(
        "The identity was removed, but some DashPay or token-list data may still be stored on this device. The app will keep trying to clear this local data automatically."
    )]
    IdentitySidecarCleanupIncomplete,

    /// The identity's saved copy in the preserved pre-update database is there
    /// but will not decode, so there is nothing this flow can restore from it.
    /// Never treated as an empty record: merging against one would look like
    /// "the previous version held nothing" and quietly close the recovery
    /// affordance on data that is actually still there. Carries no `#[source]`
    /// — the row decoder logs which column or blob failed, and the failure
    /// carries nothing else a user could act on.
    #[error(
        "The saved copy of this identity from the previous version could not be read. \
        You can still add the key by entering it on the identity's key screen."
    )]
    LegacyIdentityUnreadable { identity_id: Identifier },

    /// A restore reached the backend with an empty approval list. Nothing is
    /// ever restored without an explicit per-item decision, so an empty list is
    /// refused rather than widened into "restore everything".
    #[error(
        "Nothing was selected to restore. Check this identity's keys again, then choose what to restore."
    )]
    LegacyRecoveryNothingApproved,

    /// The identity gained password protection while the restore was waiting
    /// for the user's password, so the password that was verified no longer
    /// covers the record about to be written. The restore stops before its
    /// single write rather than sealing under a password for a different state.
    #[error(
        "This identity changed while the restore was waiting for your password. \
        Open it again and restore the keys."
    )]
    LegacyRecoveryIdentityChanged,

    /// Failed to build the identity update state transition.
    #[error("Could not build the key update transaction. Please retry.")]
    IdentityUpdateTransitionError {
        #[source]
        source_error: Box<SdkError>,
    },

    /// Failed to send a result back to the UI — the receiver was dropped.
    #[error("Internal update failed. Please retry the operation.")]
    InternalSendError,

    /// DAPI server is temporarily unavailable (gRPC Unavailable).
    #[error(
        "A Dash network server is temporarily unavailable. Please retry. \
         If this keeps happening, open Settings and choose \"Refresh DAPI endpoints\" on Mainnet or Testnet. \
         For other networks, check your saved server addresses."
    )]
    DapiUnavailable {
        #[source]
        source_error: Box<SdkError>,
    },

    /// The DAPI server certificate could not be verified.
    #[error(
        "The app could not make a secure connection to a Dash network server. \
         On Mainnet or Testnet, open Settings and choose \"Refresh DAPI endpoints\", then try again. \
         For other networks, check your saved server addresses."
    )]
    DapiInvalidCertificate {
        #[source]
        source_error: Box<SdkError>,
    },

    /// Connection to DAPI server timed out.
    #[error("Connection to a Dash network server timed out. Please retry.")]
    DapiTimeout {
        #[source]
        source_error: Box<SdkError>,
    },

    /// The client timed out waiting for a DAPI response.
    #[error("A Dash network server took too long to respond. Please retry.")]
    DapiResponseTimeout {
        #[source]
        source_error: Box<SdkError>,
    },

    /// Could not reach DAPI server because the connection failed.
    #[error("Could not reach a Dash network server. Please retry.")]
    DapiConnectionRefused {
        #[source]
        source_error: Box<SdkError>,
    },

    /// DAPI returned an internal error (gRPC Internal, non-domain).
    #[error("The Dash network returned an internal error. Please retry in a few moments.")]
    DapiInternalError {
        #[source]
        source_error: Box<SdkError>,
    },

    /// DAPI deadline exceeded (gRPC DeadlineExceeded).
    #[error("The operation took too long. Please retry — it often succeeds on the next attempt.")]
    DapiDeadlineExceeded {
        #[source]
        source_error: Box<SdkError>,
    },

    /// Access denied by DAPI server (gRPC Unauthenticated/PermissionDenied).
    #[error("Access was denied by the network server. Check your password in settings.")]
    DapiAccessDenied {
        #[source]
        source_error: Box<SdkError>,
    },

    /// DAPI server overloaded (gRPC ResourceExhausted).
    #[error("The network server is overloaded. Please wait a moment and retry.")]
    DapiResourceExhausted {
        #[source]
        source_error: Box<SdkError>,
    },

    /// No DAPI servers configured.
    #[error("No Dash network servers are configured. Please check your network settings.")]
    DapiNoAddresses {
        #[source]
        source_error: Box<SdkError>,
    },

    /// Every configured DAPI address is exhausted or currently unreachable.
    #[error("{DAPI_ENDPOINTS_EXHAUSTED_MESSAGE}")]
    DapiAllAddressesExhausted {
        #[source]
        source: std::sync::Arc<TaskError>,
    },

    /// SDK operation timed out (SdkError::TimeoutReached).
    #[error(
        "The operation did not complete within {timeout_secs} seconds. Please retry — it often succeeds on the second attempt."
    )]
    SdkTimeout {
        timeout_secs: u64,
        #[source]
        source_error: Box<SdkError>,
    },

    /// Loading an identity exceeded the app's network-request deadline.
    #[error(
        "The identity could not be loaded because the network took too long to respond. Check your connection and try again."
    )]
    IdentityLoadTimeout {
        #[source]
        source: tokio::time::error::Elapsed,
    },

    /// Fetching documents exceeded the app's network-request deadline.
    #[error(
        "The documents could not be loaded because the network took too long to respond. Check your connection and try again."
    )]
    DocumentFetchTimeout {
        #[source]
        source: tokio::time::error::Elapsed,
    },

    /// Looking up a token exceeded the app's network-request deadline.
    #[error(
        "The token or contract could not be found because the network took too long to respond. Check your connection and try again."
    )]
    TokenLookupTimeout {
        #[source]
        source: tokio::time::error::Elapsed,
    },

    /// Refreshing token balances exceeded the app's network-request deadline.
    #[error(
        "Token balances could not be refreshed because the network took too long to respond. Check your connection, then refresh the balances."
    )]
    TokenBalanceRefreshTimeout {
        #[source]
        source: tokio::time::error::Elapsed,
    },

    /// A token-balance refresh was requested while the previous pass was still running.
    #[error(
        "Token balances are still refreshing. Try again in a moment. If this continues, restart the app and try again."
    )]
    TokenBalanceRefreshInProgress,

    /// The network connection stopped during a token-balance refresh, so no
    /// fresh balances were fetched.
    #[error(
        "Token balances were not refreshed because the network connection stopped. Connect again, then refresh the balances. If this happens again, disconnect, wait a moment, and connect again."
    )]
    TokenBalanceRefreshDisconnected,

    /// Upstream's own balance pass outlasted the refresh's wait for it.
    #[error(
        "Token balances are taking longer than usual to check. Wait a moment, then refresh the balances."
    )]
    TokenBalanceRefreshTookTooLong,

    /// A token-balance refresh ran but could not read these identities'
    /// balances. The read identities have fresh results.
    #[error(
        "Some token balances could not be checked. Check your connection, then refresh the balances."
    )]
    TokenBalancesNotChecked {
        identities: Vec<dash_sdk::platform::Identifier>,
        read_identities: Vec<dash_sdk::platform::Identifier>,
    },

    /// A balance read was refused before the masternode list finished
    /// syncing: sent now, its proof could not be verified and the queried
    /// node would be banned.
    #[error("{}", NETWORK_STILL_SYNCING)]
    MasternodeListSyncPending,

    /// Connected server is behind (SdkError::StaleNode).
    #[error("The server you connected to is behind. Please retry.")]
    DapiStaleNode {
        #[source]
        source_error: Box<SdkError>,
    },

    /// The request needs a Platform feature the network does not serve yet
    /// (SdkError::ProtocolVersionNotActive); the SDK refused it without sending it.
    #[error(
        "This feature is not active on the network yet. Try again later, after the network upgrade."
    )]
    PlatformFeatureNotActive {
        #[source]
        source_error: Box<SdkError>,
    },

    /// Platform rejected the request (StateTransitionBroadcastError, unclassified cause).
    #[error("The platform rejected this request. Please check your input and try again.")]
    PlatformRejected {
        #[source]
        source_error: Box<SdkError>,
    },

    /// A DPNS username conflicts with an existing domain document.
    #[error(
        "This username is already taken. Please choose a different username and try again."
    )]
    DpnsUsernameAlreadyTaken {
        #[source]
        source_error: Box<SdkError>,
    },

    /// A DPNS label failed the shared registration-format validator.
    #[error(
        "The DPNS name format is not valid. Use 3 to 63 letters, numbers, or hyphens, without a hyphen at either end."
    )]
    InvalidDpnsName {
        validation: crate::model::dpns::DpnsNameValidationResult,
    },

    /// A DashPay memo exceeded the shared character limit.
    #[error("The payment memo is too long. Use 100 characters or fewer and try again.")]
    DashPayMemoTooLong {
        #[source]
        source: crate::model::validation::TextLengthError,
    },

    /// A searchable contract keyword fell outside the shared character range.
    #[error("A contract keyword has an invalid length. Use 3 to 50 characters and try again.")]
    InvalidContractKeywordLength {
        #[source]
        source: crate::model::validation::TextLengthError,
    },

    /// A wallet alias exceeded the shared character limit after cleaning.
    #[error("The wallet name is too long. Use 64 characters or fewer and try again.")]
    InvalidWalletAliasLength {
        #[source]
        source: crate::model::wallet::alias::AliasError,
    },

    /// Another wallet of the same kind already uses the requested alias.
    #[error("Another wallet already uses this name. Choose a different name and try again.")]
    WalletAliasAlreadyUsed {
        #[source]
        source: crate::model::wallet::alias::AliasError,
    },

    /// A document's unique values conflict with an existing entry.
    #[error(
        "This request conflicts with an existing entry. Please use different values and try again."
    )]
    PlatformEntryConflict {
        #[source]
        source_error: Box<SdkError>,
    },

    /// Platform accepted the request, but its result could not be confirmed.
    #[error(
        "Your request was submitted, but its result could not be confirmed. Check whether it completed before trying again."
    )]
    PlatformResultUnconfirmed {
        #[source]
        source_error: Box<SdkError>,
    },

    /// The SDK refused the request before sending it, or no node can answer
    /// it as asked: for example a document query no index of the contract
    /// covers. Every node answers alike and waiting changes nothing; the
    /// request itself has to change. The SDK's reason stays in the source.
    #[error(
        "This request cannot be answered the way it was entered, and waiting will not change that. Change the request, for example the query or its filters, and try again."
    )]
    PlatformRequestInvalid {
        #[source]
        source_error: Box<SdkError>,
    },

    /// Object already exists on Platform (SdkError::AlreadyExists).
    #[error("This object already exists on the platform.")]
    PlatformAlreadyExists {
        #[source]
        source_error: Box<SdkError>,
    },

    /// Operation was cancelled.
    #[error("The operation was cancelled.")]
    OperationCancelled {
        #[source]
        source_error: Box<SdkError>,
    },

    /// Identity nonce overflow — max operations reached.
    #[error("This identity has reached its maximum number of operations. Please try again later.")]
    IdentityNonceOverflow {
        #[source]
        source_error: Box<SdkError>,
    },

    /// Identity not yet indexed on Platform.
    #[error("The platform has not indexed this identity yet. Please retry in a few moments.")]
    IdentityNonceNotFound {
        #[source]
        source_error: Box<SdkError>,
    },

    /// Unclassified SDK error — the operation failed for an unrecognised reason.
    #[error("An unexpected error occurred. Please try again later.")]
    SdkError {
        #[source]
        source_error: Box<SdkError>,
    },

    /// Proof verification ran before SPV had synchronized quorum keys.
    #[error("{}", NETWORK_STILL_SYNCING)]
    MasternodeListNotReady {
        #[source]
        source_error: Box<SdkError>,
    },

    // ──────────────────────────────────────────────────────────────────────────
    // Wallet / platform-address operation errors
    // ──────────────────────────────────────────────────────────────────────────
    /// Wallet address provider could not be set up (wallet is open but derivation failed).
    #[error(
        "Could not prepare wallet addresses for sync. Please close and reopen your wallet, then retry."
    )]
    WalletAddressProviderSetupFailed {
        #[source]
        source: crate::database::WalletError,
    },

    /// A Core address could not be converted to a Platform address.
    #[error("Could not convert a wallet address for platform use. Please retry.")]
    AddressConversionFailed {
        #[source]
        source: Box<ProtocolError>,
    },

    #[error("This wallet cannot spend from this type of Platform address. Choose another address to pay from.")]
    PlatformAddressInputUnsupported,

    #[error("This wallet cannot fund that type of Platform address. Keep the funds in your Core wallet or choose another destination.")]
    PlatformFundingAddressUnsupported,

    /// Overflow while converting duffs to platform credits.
    #[error("The amount is too large to process. Please use a smaller amount.")]
    CreditCalculationOverflow { amount: u64, credits_per_duff: u64 },

    /// An advanced-send Platform amount could not be parsed.
    #[error("One of the Platform amounts is not valid. Check each amount and try again.")]
    AdvancedPlatformAmountInvalid,

    /// An advanced-send Platform output address could not be parsed.
    #[error(
        "One of the Platform output addresses is not valid. Check each address and try again."
    )]
    AdvancedPlatformOutputAddressInvalid {
        #[source]
        source_error: Box<SdkError>,
    },

    /// Duplicate advanced-send output rows exceed the Platform credit range.
    #[error(
        "The combined outputs to one Platform address exceed the maximum amount this app can process. Reduce the amounts or remove duplicate output rows, then try again."
    )]
    AdvancedPlatformOutputsOverflow,

    /// Duplicate advanced-send input rows exceed the Platform credit range.
    #[error(
        "The combined inputs from one Platform address exceed the maximum amount this app can process. Reduce the amounts or remove duplicate input rows, then try again."
    )]
    AdvancedPlatformInputsOverflow,

    /// A change address could not be derived or located in the outputs map.
    #[error("Could not prepare a change address for this transaction. Please retry.")]
    ChangeAddressUnavailable { reason: &'static str },

    /// The network rejected an orchestrated platform-address funding for a
    /// wallet-owned destination. Covers upstream SDK rejections and asset-lock
    /// broadcast rejections surfaced during `fund_from_asset_lock`. The funding
    /// lock is preserved by the orchestrator, so the user can resume it.
    #[error(
        "Funding the platform address was rejected by the network. Your funds are safe and saved as a funding lock. Wait a minute, then try funding from your existing asset lock."
    )]
    PlatformAddressFundRejected {
        #[source]
        source: Box<platform_wallet::error::PlatformWalletError>,
    },

    // ──────────────────────────────────────────────────────────────────────────
    // Asset-lock transaction errors
    // ──────────────────────────────────────────────────────────────────────────
    /// The asset lock transaction was expected in the local database but was not found.
    #[error(
        "The funding transaction could not be found locally. Please check your network connection and retry."
    )]
    AssetLockTransactionNotFoundInDatabase,

    /// An asset lock transaction has no credit outputs (malformed transaction).
    #[error(
        "The funding transaction is missing required outputs and cannot be used. Please retry creating the transaction."
    )]
    AssetLockNoCreditOutputs,

    /// Could not derive a Core address from an asset lock output script.
    #[error("Could not read the address from the funding transaction. Please retry.")]
    AssetLockAddressDerivationFailed {
        #[source]
        source: dashcore::address::Error,
    },

    // ──────────────────────────────────────────────────────────────────────────
    // Token contract errors
    // ──────────────────────────────────────────────────────────────────────────
    /// A token configuration change the app cannot make yet (the shielded
    /// pool settings), refused by `validate_supported_change` in
    /// `backend_task/tokens/update_token_config.rs` before anything is signed.
    #[error("The app cannot change this token setting yet. Choose another setting to update.")]
    TokenShieldedConfigurationUnsupported,

    /// A token at the expected position was not found in the contract.
    #[error(
        "Token at position {position} was not found in the contract. Please reload the contract and retry."
    )]
    TokenPositionNotFound { position: u16 },

    /// The token name contains whitespace or control characters.
    #[error(
        "The token name \"{}\" in {form} contains invalid characters. \
         Token names must not include spaces or control characters. Please rename and try again.",
        escape_token_name(token_name)
    )]
    InvalidTokenNameCharacter {
        form: String,
        token_name: String,
        #[source]
        source_error: Box<SdkError>,
    },

    /// The token name length is outside the allowed range.
    #[error(
        "The token {form} is {actual} UTF-8 bytes long, but must be {min} to {max} UTF-8 bytes. \
         Please adjust its length and try again."
    )]
    InvalidTokenNameLength {
        form: String,
        actual: usize,
        min: usize,
        max: usize,
        #[source]
        source_error: Box<SdkError>,
    },

    /// The token language code is not recognized.
    #[error(
        "The language code \"{language_code}\" is not valid. \
         Use a standard language code like \"en\" or \"fr\" and try again."
    )]
    InvalidTokenLanguageCode {
        language_code: String,
        #[source]
        source_error: Box<SdkError>,
    },

    /// The token's decimal places exceed the platform limit.
    #[error(
        "Token decimals cannot exceed {max_decimals}, but {decimals} was specified. \
         Please use a smaller value."
    )]
    TokenDecimalsOverLimit {
        decimals: u8,
        max_decimals: u8,
        #[source]
        source_error: Box<SdkError>,
    },

    /// The token's base supply exceeds the platform limit.
    #[error(
        "The token base supply of {base_supply} is too large. \
         Please use a smaller value."
    )]
    InvalidTokenBaseSupply {
        base_supply: u64,
        #[source]
        source_error: Box<SdkError>,
    },

    // ──────────────────────────────────────────────────────────────────────────
    // Contract errors
    // ──────────────────────────────────────────────────────────────────────────
    /// The requested data contract could not be found locally or on the platform.
    #[error(
        "The data contract could not be found. It may have been removed or the ID is incorrect."
    )]
    DataContractNotFound,

    /// The loaded username contract cannot identify a voting poll.
    #[error("The username voting information is incomplete. Refresh and try again.")]
    DpnsVotePollSchema {
        #[from]
        source: crate::model::dpns_voting::DpnsVotePollError,
    },

    // ──────────────────────────────────────────────────────────────────────────
    // Identity creation / parsing errors
    // ──────────────────────────────────────────────────────────────────────────
    /// The provided identifier could not be parsed from the input.
    #[error("The identifier you entered could not be read. Please check the format and try again.")]
    IdentifierParsingError { input: String },

    /// A masternode or evonode with this ProTxHash is already loaded. Carries
    /// the resolved identity id so the caller can point the user at the
    /// existing node.
    #[error(
        "This masternode is already loaded. Open it from the list instead of loading it again."
    )]
    DuplicateProTxHash { identity_id: Identifier },

    /// A load of this identity is already running. Carries the resolved identity
    /// id so the caller can name the node. Excludes the concurrent load that
    /// would race the duplicate check above.
    #[error(
        "This node is already being loaded. Wait for that load to finish before loading it again."
    )]
    IdentityLoadInProgress { identity_id: Identifier },

    /// The load was invalidated by removal or a scoped target changed protection.
    #[error("This identity changed while its key was loading. Open the current identity and try again.")]
    IdentityLoadSuperseded { identity_id: Identifier },

    /// The ProTxHash could not be read as a hex ProTxHash or a Base58 identity
    /// id. Carries the offending input (data, not a message).
    #[error(
        "The ProTxHash you entered could not be read. Enter a 64-character hex ProTxHash or the \
         Base58 identity ID."
    )]
    MalformedProTxHash { input: String },

    /// A syntactically valid ProTxHash resolved to no masternode or evonode on
    /// the network. Carries the resolved identity id so the user can double-check
    /// which value was looked up. Distinct from `IdentityNotFound` so the message
    /// speaks about a masternode, matching the load form the user is in.
    #[error(
        "No masternode or evonode was found on the network for this ProTxHash. Check the \
         ProTxHash and try again, or confirm the node is registered on this network."
    )]
    MasternodeNotFound { identity_id: Identifier },

    /// The identity could not be constructed from the given parameters.
    #[error("Could not create the identity. Please check your input and try again.")]
    IdentityCreationError {
        #[source]
        source: Box<ProtocolError>,
    },

    /// A new document could not be built for the active protocol version,
    /// typically one this build does not know yet.
    #[error("Could not prepare the document. Update Dash Evo Tool and try again.")]
    DocumentPreparationFailed {
        #[source]
        source: Box<ProtocolError>,
    },

    /// The identity keys could not be built in the identity key structure of
    /// the active protocol version, typically one this build does not know yet.
    #[error("Could not prepare the identity keys. Update Dash Evo Tool and try again.")]
    IdentityKeysPreparationFailed {
        #[source]
        source: Box<SdkError>,
    },

    /// A private key could not be parsed or is invalid.
    #[error("The private key you entered is invalid. Please check the format and try again.")]
    InvalidPrivateKey,

    /// The network could not be asked whether a username is free.
    #[error("{}", USERNAME_AVAILABILITY_CHECK_FAILED)]
    UsernameAvailabilityCheckFailed {
        #[source]
        source: Box<SdkError>,
    },

    /// The username stopped being available between choosing it and paying.
    #[error("This username is no longer available. Nothing was spent. Choose another username.")]
    UsernameNoLongerAvailable {
        availability: crate::model::dpns_usernames::UsernameAvailability,
    },

    #[error("The username payment terms changed. Nothing was spent. Review the name and fees again.")]
    UsernameRegistrationTermsChanged,

    /// The name's community vote already holds the most requests the network
    /// accepts; refused before anything is sent.
    #[error(
        "The vote for this username already has {max_contenders} requests, the most it accepts. Nothing was spent. Choose another username."
    )]
    UsernameContestFull { max_contenders: u16 },

    /// The identity cannot cover both registration documents (and the community
    /// vote fee, when the name needs one); refused before anything is sent.
    #[error(
        "This identity has {available_dash}, but registering this username needs {required_dash}. \
         Nothing was spent. Top up the identity and try again.",
        available_dash = format_credits_as_dash(*.available),
        required_dash = format_credits_as_dash(*.required)
    )]
    UsernameRegistrationBalanceTooLow { available: u64, required: u64 },

    /// The name request was sent, but nothing proves whether the network applied
    /// it. It may already be paid for, so this never reads as a plain failure.
    #[error(
        "The app could not confirm whether your request for this username went through. Do not pay again yet. Wait a few minutes, then check the Usernames list on your identity. If the name is not there, try again."
    )]
    UsernameRegistrationUnconfirmed {
        #[source]
        source_error: Box<SdkError>,
    },

    /// Username requests or preferences could not be read or written on this device.
    #[error(
        "Your username settings could not be saved on this device. Check available disk space and try again."
    )]
    UsernameStorage {
        #[source]
        source: crate::wallet_backend::KvAdapterError,
    },

    /// The status of username requests could not be read from the network.
    #[error(
        "Username request status can't be updated right now. Check your internet connection and try again."
    )]
    UsernameRequestRefreshFailed {
        #[source]
        source: Box<SdkError>,
    },

    /// Fetching DPNS names for an identity failed.
    #[error("Could not look up names for this identity. Please check your connection and retry.")]
    DpnsFetchError {
        #[source]
        source: Box<SdkError>,
    },

    /// An asset lock's private key could not be matched to a wallet address.
    #[error(
        "The funding transaction does not match your wallet. \
         Make sure you are using the correct wallet."
    )]
    AssetLockNotValidForWallet,

    /// The instant lock proof has expired and the transaction is not yet chain-locked.
    #[error(
        "This funding transaction cannot be used right now. The verification has expired and the \
         transaction is not yet confirmed. Please wait a few minutes and retry."
    )]
    AssetLockInstantLockExpiredNotChainlocked,

    /// The instant lock proof signature could not be verified by the platform.
    #[error(
        "The transaction could not be verified instantly. \
         Please wait for it to be included in a block and retry."
    )]
    AssetLockInstantLockProofInvalid {
        #[source]
        source_error: Box<SdkError>,
    },

    /// The identity doesn't have enough Platform credits for this operation.
    #[error(
        "Not enough balance. You have {available_dash} but this operation requires {required_dash}. \
         Please top up your identity first.",
        available_dash = format_credits_as_dash(*.available),
        required_dash = format_credits_as_dash(*.required)
    )]
    IdentityInsufficientBalance {
        available: u64,
        required: u64,
        #[source]
        source_error: Box<SdkError>,
    },

    /// The asset lock transaction outpoint does not have enough remaining balance.
    #[error(
        "Not enough funds in this transaction to complete the operation. \
         Available: {available_dash}, required: {required_dash}. \
         Try using a different funding source or top up first.",
        available_dash = format_credits_as_dash(*.available),
        required_dash = format_credits_as_dash(*.required)
    )]
    AssetLockOutPointInsufficientBalance {
        available: u64,
        required: u64,
        #[source]
        source_error: Box<SdkError>,
    },

    /// The funding transaction output has already been used for another operation.
    #[error(
        "This deposit has already been used and cannot be used again. Choose a different deposit, or start a new deposit."
    )]
    AssetLockOutPointAlreadyConsumed {
        #[source]
        source_error: Box<SdkError>,
    },

    /// Fetching address information from the platform failed.
    #[error("Could not retrieve address information from the platform. Please retry.")]
    PlatformFetchError {
        #[source]
        source: Box<SdkError>,
    },

    // ──────────────────────────────────────────────────────────────────────────
    // Network restriction errors
    // ──────────────────────────────────────────────────────────────────────────
    /// The requested operation is not available on the current network.
    #[error(
        "{operation} is only available on {allowed_networks}. Switch to a supported network and retry."
    )]
    OperationNotAvailableOnNetwork {
        operation: &'static str,
        allowed_networks: &'static str,
    },

    /// The requested operation requires Dash Core (RPC) and cannot run in light-wallet (SPV) mode.
    ///
    /// The `operation` field is preserved for diagnostic purposes (Debug / log inspection)
    /// but is intentionally omitted from the user-facing `Display` text so the message is a
    /// single complete sentence — no fragment composition, safe for i18n extraction.
    #[error(
        "This action is only available when connected to Dash Core. Switch to Dash Core in Settings and retry."
    )]
    OperationRequiresDashCore { operation: &'static str },

    // ──────────────────────────────────────────────────────────────────────────
    // Platform info errors
    // ──────────────────────────────────────────────────────────────────────────
    /// Fetching platform information failed.
    #[error("Could not retrieve platform information. Please check your connection and retry.")]
    PlatformInfoFetchError {
        #[source]
        source: Box<SdkError>,
    },

    // ──────────────────────────────────────────────────────────────────────────
    // Encryption errors
    // ──────────────────────────────────────────────────────────────────────────
    /// An encryption or decryption operation failed.
    #[error("Could not process encrypted data. Please check your keys and try again.")]
    EncryptionError { detail: String },

    /// Sending a contact request needs the sender wallet's recovery phrase to
    /// derive the contact's payment addresses, but no unlocked wallet holding
    /// that recovery phrase is available for the identity.
    #[error(
        "Unlock the wallet for this identity before sending a contact request, so payments can reach the right addresses."
    )]
    ContactWalletSeedUnavailable,

    /// The scanned text is not a DashPay contact QR code (DIP-15
    /// `dash:?du=…&dapk=…`), as upstream platform-wallet's codecs read it.
    #[error(
        "This is not a DashPay contact QR code. Scan your contact's QR code again, or ask them for a new one."
    )]
    ContactQrInvalid {
        #[source]
        source: std::sync::Arc<platform_wallet::error::PlatformWalletError>,
    },

    /// The scanned contact QR code's auto-accept key has expired.
    #[error("This contact QR code has expired. Ask your contact for a new one.")]
    ContactQrExpired,

    /// The identity has no wallet on this device whose recovery phrase can
    /// derive its contact QR code's auto-accept key.
    #[error(
        "This identity's wallet is not on this device, so it cannot create a contact QR code. Import the wallet that created the identity and try again."
    )]
    ContactQrWalletMissing,

    /// Upstream platform-wallet could not build the contact QR code, for
    /// example because the identity has no username to put in it.
    #[error(
        "The contact QR code could not be created. Make sure this identity has a username, then try again."
    )]
    ContactQrBuildFailed {
        #[source]
        source: std::sync::Arc<platform_wallet::error::PlatformWalletError>,
    },

    /// Deriving the per-contact encryption keys from the wallet's recovery
    /// phrase failed. The seam already proved the seed is present, so this is a
    /// derivation-math failure rather than a missing wallet.
    #[error("Could not prepare the encryption keys for this contact. Please try again.")]
    ContactKeyDerivationFailed {
        #[source]
        source: Box<dash_sdk::dpp::key_wallet::bip32::Error>,
    },

    // ──────────────────────────────────────────────────────────────────────────
    // Wallet persistence errors
    // ──────────────────────────────────────────────────────────────────────────
    /// A wallet record could not be found or updated in the local database.
    #[error("Could not update wallet settings. Please restart the application and try again.")]
    WalletDatabasePersistError,

    // ──────────────────────────────────────────────────────────────────────────
    // Identity key errors
    // ──────────────────────────────────────────────────────────────────────────
    /// The identity's master key was not found in the local key store.
    #[error(
        "The master key for this identity could not be found. Make sure the identity was created from this wallet."
    )]
    MasterKeyNotFound,

    /// A private document type of a contract takes entries too small for its
    /// largest document. Platform would register the type, but no full
    /// document fits it and its entry size can never change, so the request
    /// is refused before signing. Sizes are in bytes.
    ///
    /// The refusal does not say whether the type is new or already
    /// registered, and the remedy differs: only a new type can take a larger
    /// entry size. The message gives both.
    #[error(
        "The private document type {document_type} stores entries of {entry_size} bytes, but its largest document needs {minimum_entry_size}. For a new type, set its entry size to at least {minimum_entry_size}. For a type that is already registered, the entry size cannot change: make the added fields smaller, remove them, or define a new type."
    )]
    PrivateDocumentEntrySizeTooSmall {
        document_type: String,
        entry_size: u32,
        minimum_entry_size: u32,
        #[source]
        source_error: Box<SdkError>,
    },

    /// A field of a private document type sets no largest value, so no entry
    /// size holds every document of the type. Refused before signing.
    #[error(
        "The field {property} of the private document type {document_type} has no maximum size. Give it a maximum size and try again."
    )]
    PrivateDocumentPropertyUnbounded {
        document_type: String,
        property: String,
        #[source]
        source_error: Box<SdkError>,
    },

    /// No withdrawal-capable key with locally-held private material was available
    /// to sign the operation (Platform requires a Transfer or Owner key you control).
    #[error(
        "This identity does not have a Transfer or Owner key that you can sign with. \
         Open the Key Info screen for this identity, add a key whose private key you hold, then try again."
    )]
    NoWithdrawalSigningKey {
        #[source]
        source_error: Box<SdkError>,
    },

    // ──────────────────────────────────────────────────────────────────────────
    // Signing key refusals and key limits (protocol version 14)
    // ──────────────────────────────────────────────────────────────────────────
    /// The signing key's expiry time has passed.
    #[error(
        "The key used to sign this action expired and can no longer sign. Choose a different key, or add a new key to this identity, then try again."
    )]
    SigningKeyExpired {
        key_id: KeyID,
        /// When the key expired, in milliseconds since the Unix epoch.
        expired_at_ms: u64,
        #[source]
        source_error: Box<SdkError>,
    },

    /// The signing key has spent its whole budget.
    #[error(
        "The key used to sign this action has used up its spending limit and can no longer sign. Raise the key's spending limit or choose a different key, then try again."
    )]
    SigningKeyBudgetExhausted {
        key_id: KeyID,
        #[source]
        source_error: Box<SdkError>,
    },

    /// The action costs more than the signing key's remaining budget.
    #[error(
        "This action costs {required_dash}, but the key used to sign it has only {remaining_dash} of its spending limit left. Raise the key's spending limit or choose a different key, then try again.",
        required_dash = format_credits_as_dash(*.required_budget),
        remaining_dash = format_credits_as_dash(*.remaining_budget)
    )]
    SigningKeyBudgetExceeded {
        key_id: KeyID,
        remaining_budget: Credits,
        required_budget: Credits,
        #[source]
        source_error: Box<SdkError>,
    },

    /// A contract-bound key signed something outside its contract bounds.
    #[error(
        "The key used to sign this action is limited to other contracts or documents, so it cannot sign this one. Choose a different key, then try again."
    )]
    SigningKeyOutOfContractBounds {
        key_id: KeyID,
        #[source]
        source_error: Box<SdkError>,
    },

    /// A contract-bound key signed an action that is not a document or token
    /// operation.
    #[error(
        "The key used to sign this action is limited to one contract, so it cannot sign this kind of action. Choose a key that is not limited to a contract, then try again."
    )]
    SigningKeyContractBoundForNonBatch {
        key_id: KeyID,
        #[source]
        source_error: Box<SdkError>,
    },

    /// Key limits were requested that do not pass validation.
    #[error(transparent)]
    InvalidKeyLimits {
        #[from]
        source: crate::model::identity_key_limits::KeyLimitsError,
    },

    /// An identity this device holds is not on the network (e.g. it was
    /// never registered, or the network was reset).
    #[error(
        "This identity could not be found on the network. Refresh the identity, then try again."
    )]
    IdentityMissingOnNetwork { identity_id: Identifier },

    /// The key to change is not among the identity's keys on the network.
    #[error(
        "This key is no longer part of the identity on the network. Refresh the identity to see its current keys."
    )]
    IdentityKeyNotFound { key_id: KeyID },

    /// A key whose purpose or security level may never be bound to a
    /// contract was requested with contract bounds.
    #[error(
        "Only encryption and decryption keys, and authentication keys below the master level, can be limited to one contract. Add this key without contract bounds, or choose another purpose or security level."
    )]
    KeyCannotBeBound,

    #[error(transparent)]
    InvalidBoundDocumentType(#[from] crate::model::identity_key_limits::InvalidBoundDocumentType),

    #[error("The selected contract does not exist. Check the contract ID and try again.")]
    BoundContractNotFound { contract_id: Identifier },

    #[error("The selected contract does not define this document type. Choose a document type from that contract and try again.")]
    BoundDocumentTypeNotFound { contract_id: Identifier },

    #[error("The selected contract could not be checked. Check your connection and try again.")]
    BoundContractFetchFailed {
        contract_id: Identifier,
        #[source]
        source: Box<SdkError>,
    },

    /// No key this device holds may sign a key limits update: that takes a
    /// MASTER key, or a CRITICAL authentication key with no limits and no
    /// contract bounds.
    #[error(
        "Changing key limits needs this identity's master key, or a critical key that has no limits and is not limited to a contract. Import one of them on this device, then try again."
    )]
    NoKeyLimitsSigningKey,

    /// A key limits update was accepted on the network, but storing the
    /// updated key on this device afterward failed. The broadcast and the
    /// local write cannot be atomic; this reports the change as made rather
    /// than as failed, so the user does not retry a change already applied.
    #[error(
        "The key's new limits are set on the network, but they could not be saved on this device. Refresh the identity to load them."
    )]
    KeyLimitsRaisedButNotSaved {
        #[source]
        source: Box<TaskError>,
    },

    /// A key limits update was accepted on the network and the updated key
    /// is stored on this device, but the identity's balance after the fee
    /// could not be read. The stored balance is the one before the update.
    /// `source` is `None` when Platform reported no balance for the identity.
    #[error(
        "The key's new limits are set, but the identity's new balance could not be read. Refresh the identity to see its balance."
    )]
    KeyLimitsRaisedButBalanceNotRefreshed {
        #[source]
        source: Option<Box<TaskError>>,
    },

    /// Platform refused a key whose expiry is not in the future.
    #[error(
        "The key's expiry is already in the past, so the network refused the change. Choose a later expiry, then try again."
    )]
    KeyExpiryInPast {
        key_id: KeyID,
        #[source]
        source_error: Box<SdkError>,
    },

    /// Platform refused a limits update that does not raise the stored limit,
    /// typically because the key changed since it was loaded.
    #[error(
        "The key's limits have changed since they were loaded, so the new value would not raise them. Refresh the identity, then try again."
    )]
    KeyLimitNotRaised {
        key_id: KeyID,
        #[source]
        source_error: Box<SdkError>,
    },

    /// Platform refused raising a limit the key does not have.
    #[error(
        "This key does not have that limit, and a limit can only be raised, not added. Refresh the identity to see the key's current limits."
    )]
    KeyLimitNotSet {
        key_id: KeyID,
        #[source]
        source_error: Box<SdkError>,
    },

    /// A key with limits was used to sign a key limits update.
    #[error(
        "A key with its own spending limit or expiry cannot change key limits. Use the identity's master key instead, then try again."
    )]
    KeyLimitsSignerHasLimits {
        key_id: KeyID,
        #[source]
        source_error: Box<SdkError>,
    },

    /// Platform refused limits on a key that may not carry them, or a zero
    /// budget.
    #[error(
        "The network refused these key limits. Only authentication keys below the master level can have them, and a spending limit must be above zero. Adjust the limits, then try again."
    )]
    KeyLimitsRefused {
        key_id: KeyID,
        #[source]
        source_error: Box<SdkError>,
    },

    /// Platform refused a key limits update that raises nothing.
    #[error(
        "The network refused this change because it raises nothing. Enter an amount to add to the spending limit or a number of days to extend the expiry, then try again."
    )]
    KeyLimitsUpdateEmpty {
        key_id: KeyID,
        #[source]
        source_error: Box<SdkError>,
    },

    /// The key to change is disabled.
    #[error("This key is disabled, so it cannot be used or changed. Choose a different key.")]
    IdentityKeyDisabled {
        key_id: KeyID,
        #[source]
        source_error: Box<SdkError>,
    },

    // ──────────────────────────────────────────────────────────────────────────
    // Document action fees, moderation and gas sponsorship (protocol version 14)
    // ──────────────────────────────────────────────────────────────────────────
    /// A document action's fee agreement is missing or names another fee
    /// than the document type declares; refused before anything is signed.
    #[error(transparent)]
    ActionFeeAgreement {
        #[from]
        source: crate::model::fee_estimation::ActionFeeAgreementError,
    },

    /// The document type charges an action fee and the transition carried no
    /// agreement to it.
    #[error("{}", crate::model::fee_estimation::ActionFeeAgreementError::NotConfirmed)]
    DocumentActionFeeNotAgreed {
        #[source]
        source_error: Box<SdkError>,
    },

    /// The fee the transition agreed to differs from the one the document
    /// type declares.
    #[error("{}", crate::model::fee_estimation::ActionFeeAgreementError::Outdated)]
    DocumentActionFeeChanged {
        #[source]
        source_error: Box<SdkError>,
    },

    /// Network fees rose past the increase the fee agreement tolerates.
    /// The node-reported multipliers are unproven and never enter the cache.
    #[error(
        "Network fees rose by more than {increase_tolerance_percent}% since you confirmed the contract fee, so the network refused the action. Create and confirm a new action after checking the current fee."
    )]
    DocumentActionFeeMultiplierRose {
        known_fee_multiplier_permille: u64,
        current_fee_multiplier_permille: u64,
        increase_tolerance_percent: u16,
        #[source]
        source_error: Box<SdkError>,
    },

    /// A document action was refused because network fees rose, and the
    /// proved refresh of the current fees failed, so the cached fee
    /// multiplier (and the next quote) keeps its previous value.
    #[error(
        "Network fees rose by more than {increase_tolerance_percent}% since you confirmed the contract fee, so the network refused the action. The current network fees could not be loaded, so the contract fee could not be updated. Check your connection, wait a moment, and then try again."
    )]
    DocumentActionFeeMultiplierNotRefreshed {
        increase_tolerance_percent: u16,
        /// Why the proved epoch refresh failed.
        #[source]
        source_error: Box<SdkError>,
    },

    /// The identity is banned on the contract.
    #[error(
        "This identity is banned from contract {} and cannot act on its documents. Use a different identity for this contract.",
        contract_id.to_string(Encoding::Base58)
    )]
    ContractUserBanned {
        contract_id: Identifier,
        identity_id: Identifier,
        #[source]
        source_error: Box<SdkError>,
    },

    /// The identity is suspended on the contract until a given time.
    #[error(
        "This identity is suspended from contract {} until {}. Wait until then, or use a different identity for this contract.",
        contract_id.to_string(Encoding::Base58),
        crate::model::datetime::local_date_time_from_unix_millis(*until_ms)
    )]
    ContractUserSuspended {
        contract_id: Identifier,
        identity_id: Identifier,
        /// End of the suspension, in milliseconds since the Unix epoch.
        until_ms: u64,
        #[source]
        source_error: Box<SdkError>,
    },

    /// The contract owner sponsoring the gas cannot cover it.
    #[error(
        "The contract owner pays the network fee for this action but does not have enough credits for it right now. Try again later."
    )]
    GasSponsorInsufficientBalance {
        sponsor_id: Identifier,
        balance: Credits,
        required_balance: Credits,
        #[source]
        source_error: Box<SdkError>,
    },

    /// The transition asked for a gas payer the document type does not offer.
    #[error(
        "This document type does not let that party pay the network fee for this action. Pay the fee as the document type allows, then try again."
    )]
    GasFeesPaidByNotAllowed {
        #[source]
        source_error: Box<SdkError>,
    },

    /// The transitions of one batch named different gas payers.
    #[error(
        "The actions in this request name different payers for the network fee. Send them one at a time, then try again."
    )]
    InconsistentGasFeesPayerInBatch {
        #[source]
        source_error: Box<SdkError>,
    },

    // ──────────────────────────────────────────────────────────────────────────
    // Username, vote and token transfer refusals (protocol versions 14 and 15)
    // ──────────────────────────────────────────────────────────────────────────
    /// The contest for the requested name already holds the most contenders it
    /// accepts.
    #[error(
        "Too many people have already asked for this username, so no one else can join. Choose a different username."
    )]
    DocumentContestContendersLimitReached {
        max_contenders: u16,
        #[source]
        source_error: Box<SdkError>,
    },

    /// The token cannot be moved to another identity, so a transfer, or a
    /// payment that moves it, is refused.
    #[error(
        "Token {} cannot be moved to another identity, so this action is not possible. Use a different token.",
        token_id.to_string(Encoding::Base58)
    )]
    TokenNotTransferable {
        token_id: Identifier,
        #[source]
        source_error: Box<SdkError>,
    },

    /// The vote choice is not allowed for this contest: a lock on a name that
    /// cannot be locked, or a vote towards an identity that is not competing.
    #[error(
        "This vote is not allowed for this username. Vote for one of the identities that asked for it, or choose another option, then vote again."
    )]
    VoteChoiceNotAllowed {
        #[source]
        source_error: Box<SdkError>,
    },

    /// Another identity committed to the same name earlier, so its request
    /// comes first.
    #[error("Someone else asked for this username first. Choose a different username.")]
    ReferencedDocumentPreceded {
        document_id: Identifier,
        preceding_document_id: Identifier,
        #[source]
        source_error: Box<SdkError>,
    },

    /// A token that cannot be transferred cannot be tradeable either.
    #[error(
        "The token at position {token_position} cannot be traded because it cannot be transferred. Allow transfers or turn trading off, then try again."
    )]
    NonTransferableTokenTradeable {
        token_position: u16,
        #[source]
        source_error: Box<SdkError>,
    },

    // ──────────────────────────────────────────────────────────────────────────
    // indexOnly documents (protocol version 14)
    // ──────────────────────────────────────────────────────────────────────────
    /// The network does not accept the delete of an indexOnly entry yet.
    #[error(
        "This network does not support deleting entries of this document type yet. Try again after the network upgrades."
    )]
    IndexOnlyDeleteNotSupported,

    /// An action other than a delete by values was asked of an indexOnly
    /// entry: such entries are rebuilt from the network's indexes and can
    /// only be deleted, by the values they were created with.
    #[error(
        "Entries of this document type are read-only: they cannot be edited, replaced, transferred or sold. Use Delete Document if this type and network support deletion by values."
    )]
    IndexOnlyDocumentReadOnly,

    /// The values an indexOnly delete was asked with would be refused.
    #[error(transparent)]
    IndexOnlyDeleteRefused {
        #[from]
        source: crate::model::index_only_document::IndexOnlyDeleteError,
    },

    // ──────────────────────────────────────────────────────────────────────────
    // Contract fee pots (protocol version 14)
    // ──────────────────────────────────────────────────────────────────────────
    /// The claiming identity has no key allowed to sign a fee claim.
    #[error(
        "Claiming contract fees needs a critical authentication key that is not limited to a contract. Add such a key to this identity, then try again."
    )]
    NoFeeClaimSigningKey,

    /// A fee claim was paid out on the network, but storing the claimant's
    /// new balance on this device afterward failed. Reported as paid out
    /// rather than as failed, so the user does not retry a claim already made.
    #[error(
        "The fees were paid out, but the identity's new balance could not be saved on this device. Refresh the identity to see its new balance."
    )]
    ContractFeesClaimedButBalanceNotSaved {
        #[source]
        source: Box<TaskError>,
    },

    /// The claiming identity is not a recipient of the pot.
    #[error(
        "Only the contract owner can claim the owner's fees, and only a moderator can claim the moderators' fees. Choose an identity that receives these fees, then try again."
    )]
    ContractFeeClaimNotAllowed {
        #[source]
        source_error: Box<SdkError>,
    },

    /// The pot was already paid out in the current epoch.
    #[error(
        "These fees were already claimed in the current epoch. Fees can be claimed once per epoch, so try again in the next one."
    )]
    ContractFeesAlreadyClaimedThisEpoch {
        epoch_index: u16,
        #[source]
        source_error: Box<SdkError>,
    },

    /// The pot holds nothing to pay out.
    #[error("There are no fees to claim yet. Try again after users have paid fees to this contract.")]
    ContractFeesNothingToClaim {
        #[source]
        source_error: Box<SdkError>,
    },

    // ──────────────────────────────────────────────────────────────────────────
    // Contract authoring (protocol version 14)
    // ──────────────────────────────────────────────────────────────────────────
    /// A replace changed a property the document type declares immutable.
    #[error(
        "One of the fields you changed cannot be changed after the document is created. Keep the original values of its fixed fields, then try again."
    )]
    DocumentImmutablePropertyChanged {
        // The node's names for the document type and the property stay in
        // `source_error` only: unproven text, never copied into the variant.
        document_id: Identifier,
        #[source]
        source_error: Box<SdkError>,
    },

    /// A `deletableDocument` reference points at a document type whose
    /// documents cannot be deleted.
    #[error(
        "This contract refers to documents that can never be deleted as if they could be. Make that reference a permanent document reference, then try again."
    )]
    ReferencedDocumentTypeNotDeletable {
        // The node's names for the document type and the reference path stay
        // in `source_error` only: unproven text, never copied into the variant.
        contract_id: Identifier,
        #[source]
        source_error: Box<SdkError>,
    },

    /// A document type charges moderators a fee the contract has no
    /// moderation for.
    #[error(
        "A document type in this contract charges a fee for moderators, but the contract has no moderation. Remove the moderators' part of the fee, then try again."
    )]
    DocumentActionFeesWithoutModeration {
        // The node's name for the document type stays in `source_error` only:
        // unproven text, never copied into the variant.
        #[source]
        source_error: Box<SdkError>,
    },

    /// A once-per-identity distribution amount is zero or above the maximum.
    #[error(
        "The amount each identity can claim must be between 1 and {max_amount}. Enter an amount in that range, then try again."
    )]
    InvalidOncePerIdentityDistributionAmount {
        amount: u64,
        max_amount: u64,
        #[source]
        source_error: Box<SdkError>,
    },

    /// The pre-programmed distributions of one time add up to more than the
    /// maximum.
    #[error(
        "The scheduled token distributions at {} add up to more than the allowed maximum. Lower those amounts, then try again.",
        crate::model::datetime::local_date_time_from_unix_millis(*timestamp_ms)
    )]
    PreProgrammedDistributionOverLimit {
        token_position: u16,
        /// The distribution time, in milliseconds since the Unix epoch.
        timestamp_ms: u64,
        #[source]
        source_error: Box<SdkError>,
    },

    // ──────────────────────────────────────────────────────────────────────────
    // Token query errors
    // ──────────────────────────────────────────────────────────────────────────
    /// Querying token data from the platform failed.
    #[error("Could not retrieve token information from the platform. Please retry.")]
    TokenQueryError { detail: String },

    /// A once-per-identity token claim succeeded, but this device could not
    /// record that it was made. Without the record, the claim may be offered
    /// again, and Platform refuses (and charges for) a second claim.
    #[error(
        "The tokens were claimed, but this device could not save that this identity has claimed them. Do not claim this token again with this identity, because the claim would be refused."
    )]
    TokensClaimedButClaimNotRecorded {
        #[source]
        source: Box<TaskError>,
    },

    /// The identity already took its single claim of a token's
    /// once-per-identity distribution, so Platform refused another one.
    #[error(
        "This identity has already claimed its share of this token. Each identity can claim it only once, so there is nothing more to claim."
    )]
    TokenOncePerIdentityAlreadyClaimed {
        token_id: Identifier,
        identity_id: Identifier,
        /// Block time of the claim that was paid, in milliseconds.
        claimed_at_ms: u64,
        #[source]
        source_error: Box<SdkError>,
    },

    /// A token operation failed for a reason the SDK error classification has
    /// no specific variant for. Built by [`TaskError::from_token_operation`],
    /// which prefers the specific variant whenever there is one.
    #[error("{}", operation.failure_message())]
    TokenOperationFailed {
        operation: TokenOperationKind,
        #[source]
        source_error: Box<SdkError>,
    },

    /// Platform refused a token operation for a reason with no dedicated
    /// variant. Built by [`TaskError::from_token_operation`].
    #[error("{}", operation.rejection_message())]
    TokenOperationRejected {
        operation: TokenOperationKind,
        #[source]
        source_error: Box<SdkError>,
    },

    /// The token does not have a perpetual distribution configured — no rewards to claim.
    #[error("This token does not have perpetual distribution, so there are no rewards to claim.")]
    TokenNoPerpetualDistribution,

    /// The recipient identity does not exist on Platform (e.g. during a token mint).
    #[error(
        "The recipient identity `{recipient_id}` does not exist on the platform. \
         Check the ID and try again, or create the identity first."
    )]
    TokenRecipientIdentityNotFound {
        recipient_id: String,
        #[source]
        source_error: Box<SdkError>,
    },

    /// The identity's token account is not frozen, so an unfreeze / destroy-frozen action
    /// cannot proceed.
    #[error(
        "Identity `{identity_id}` is not frozen for token `{token_id}`, so `{action}` cannot proceed. \
         Refresh the frozen-account list and try again."
    )]
    TokenAccountNotFrozen {
        identity_id: String,
        token_id: String,
        action: String,
        #[source]
        source_error: Box<SdkError>,
    },

    // ──────────────────────────────────────────────────────────────────────────
    // Contract schema errors
    // ──────────────────────────────────────────────────────────────────────────
    /// The contract structure does not match expectations (e.g. missing contested index).
    #[error("The contract structure is unexpected. Please update the application.")]
    ContractSchemaMismatch { detail: &'static str },

    /// Platform returned a different contract after accepting an update.
    #[error(
        "The platform returned contract {returned} instead of {expected}. Please try the update again."
    )]
    UpdatedContractIdMismatch {
        expected: Identifier,
        returned: Identifier,
    },

    // ──────────────────────────────────────────────────────────────────────────
    // Withdrawal document parsing errors
    // ──────────────────────────────────────────────────────────────────────────
    /// A withdrawal document could not be fully read (missing timestamp, invalid status, etc.).
    #[error(
        "Could not read the withdrawal details. The data may be incomplete or in an unexpected format. Please retry."
    )]
    WithdrawalDocumentParsingError(
        #[from] crate::backend_task::platform_info::WithdrawalParseError,
    ),

    // ──────────────────────────────────────────────────────────────────────────
    // SDK / RPC setup errors
    // ──────────────────────────────────────────────────────────────────────────
    /// The Dash Platform SDK could not be initialised with the current config,
    /// or a context provider could not be bound to the current AppContext.
    #[error(
        "Could not connect to the Dash network. Please check your network settings and restart the application."
    )]
    SdkInitializationFailed {
        #[source]
        source: Box<SdkError>,
    },

    /// The Core wallet name supplied by the user is syntactically invalid.
    #[error("The Core wallet name '{name}' is invalid. Please check your wallet configuration.")]
    InvalidCoreWalletName { name: String },

    /// Dash Core has no wallets loaded — required for wallet-scoped RPC calls.
    #[error("No wallets are loaded in Dash Core. Please open a wallet in Dash Core and retry.")]
    NoCoreWalletsLoaded,

    // ──────────────────────────────────────────────────────────────────────────
    // Wallet key / address errors
    // ──────────────────────────────────────────────────────────────────────────
    /// A private key for a wallet address could not be found or derived.
    #[error(
        "Could not find the key for this address in your wallet. Please check your wallet and retry."
    )]
    WalletKeyLookupFailed,

    /// A wallet-key derivation was requested at the empty derivation path. The
    /// empty path IS the BIP-32 root, so deriving there yields the wallet's
    /// master key rather than an address key — refused at the chokepoint every
    /// key-bearing wallet task shares, never at an individual caller.
    #[error(
        "This address has no known derivation path, so its private key cannot be shown or used. Choose an address with a known derivation path."
    )]
    RootKeyDerivationRefused,

    /// A wallet address or identity-auth key could not be derived. The upstream
    /// detail (a legacy `String`) is logged at the call site, never stored here.
    #[error("Could not generate a wallet address. Please check your wallet and retry.")]
    WalletAddressDerivationFailed,

    /// A new Platform (DIP-17/18) receive address could not be derived or
    /// registered. The underlying detail is logged, never shown to the user.
    #[error("Could not generate a Platform receive address. Please check your wallet and retry.")]
    WalletPlatformReceiveAddressFailed,

    /// Signing a message with a wallet-derived key failed during derivation or
    /// signing. The underlying detail is logged, never shown to the user.
    #[error("Could not sign the message. Please check your wallet and retry.")]
    WalletMessageSigningFailed,

    /// The selected key type cannot be used to sign a message in this tool.
    #[error("This key type cannot sign a message. Please choose an ECDSA key and try again.")]
    WalletMessageSignUnsupportedKeyType,

    // ──────────────────────────────────────────────────────────────────────────
    // Payment errors
    // ──────────────────────────────────────────────────────────────────────────
    /// A recipient address could not be parsed or is invalid.
    #[error("The recipient address '{address}' is not valid. Please check the address and retry.")]
    InvalidRecipientAddress {
        address: String,
        #[source]
        source: dashcore::address::Error,
    },

    /// A recipient address was parsed but does not match the current network.
    #[error(
        "The address does not match the current network. Please check that you are on the correct network."
    )]
    AddressNetworkMismatch {
        #[source]
        source: dashcore::address::Error,
    },

    /// The payment had no recipients. A transaction must pay at least one
    /// address, so the request is rejected before any funds move.
    #[error("Add at least one recipient before sending a payment.")]
    PaymentNoRecipients,

    /// Tracked-lock funding was invoked with no recipients. The UI always
    /// supplies at least one, so this is a caller-contract violation (a future
    /// programmatic caller, not a normal user action) rejected before any
    /// pool-membership lookup or broadcast.
    #[error("No funding recipients were provided for this asset lock.")]
    NoFundingRecipients,

    /// A recipient was given a zero amount. Sending nothing wastes the network
    /// fee and is almost always a slip, so it is rejected up front.
    #[error("Enter an amount greater than zero for every recipient, then try again.")]
    PaymentZeroAmount,

    /// The wallet has no UTXOs available to cover the payment.
    #[error("Your wallet has no available funds to spend. Please receive some Dash first.")]
    NoUtxosAvailable,

    /// The wallet balance is too low to cover the requested amount plus fees.
    /// Both amounts are in duffs and are shown in Dash.
    #[error(
        "You do not have enough Dash. You have {available_dash} but need {required_dash}. Add more funds, or enter a smaller amount, and try again.",
        available_dash = format_duffs_as_dash(*.available),
        required_dash = format_duffs_as_dash(*.required)
    )]
    InsufficientFunds { available: u64, required: u64 },

    /// The output amount is smaller than the transaction fee.
    #[error(
        "The amount is too small to cover the {fee} duff transaction fee. Please send a larger amount."
    )]
    OutputTooSmallForFee { fee: u64 },

    /// A signature hash for a transaction input could not be computed.
    #[error("Could not sign the transaction. Please retry.")]
    SighashComputationFailed {
        #[source]
        source: dashcore::sighash::Error,
    },

    /// Could not access wallet information from the SPV manager.
    #[error("Your wallet is still loading. Please wait a moment and try again.")]
    WalletInfoUnavailable,

    /// Expected BIP44 account not found at the given index.
    #[error("Your wallet needs to be refreshed before sending. Please refresh and try again.")]
    MissingBip44Account { index: u32 },

    /// Could not derive a change address from the wallet account.
    #[error("Could not prepare the transaction. Please refresh your wallet and try again.")]
    ChangeAddressDerivation {
        #[source]
        source: dash_sdk::dpp::key_wallet::Error,
    },

    // ──────────────────────────────────────────────────────────────────────────
    // Token query errors (identity / recipient validation)
    // ──────────────────────────────────────────────────────────────────────────
    /// No local identities are registered — a prerequisite for token queries.
    #[error("No registered identities found. Please register an identity first.")]
    NoIdentitiesFound,

    /// The current identity is not the contract owner who can claim this token's distribution.
    #[error(
        "This token distribution can only be claimed by the contract owner ({contract_owner}). Your identity is not the contract owner."
    )]
    NotContractOwner { contract_owner: String },

    /// The current identity is not the specific identity designated as the token distribution recipient.
    #[error(
        "This token distribution can only be claimed by the designated recipient ({designated_recipient}). Your identity is not the designated recipient."
    )]
    NotDesignatedTokenRecipient { designated_recipient: String },

    /// The current identity is not an evonode, which is required for this token distribution.
    #[error(
        "This token distribution is only for evonode identities. Your identity is not registered as an evonode."
    )]
    NotEvonode,

    // ──────────────────────────────────────────────────────────────────────────
    // Wallet-based identity loading errors
    // ──────────────────────────────────────────────────────────────────────────
    /// No on-chain identity was found for the requested wallet derivation index.
    #[error(
        "Could not find an identity for wallet index {identity_index} after checking {auth_key_count} keys. Try expanding the search range."
    )]
    WalletIdentityNotFound {
        identity_index: u32,
        auth_key_count: usize,
        wallet_seed_hash: crate::model::wallet::WalletSeedHash,
    },

    /// The identity returned by the platform does not contain the queried authentication key.
    #[error(
        "The identity retrieved does not match your wallet key. Please check you are using the correct wallet."
    )]
    WalletIdentityKeyMismatch,

    /// None of the identity's public keys could be matched to wallet derivation paths.
    #[error(
        "Could not match any identity keys to your wallet. Please check your wallet and retry."
    )]
    NoMatchingWalletKeys,

    /// The derivation path for the queried identity key was not found in the wallet.
    #[error(
        "Could not locate this identity key's information in your wallet. Please check your wallet configuration."
    )]
    WalletKeyDerivationPathNotFound,

    /// Wallet scan completed but no identities were found up to the requested index.
    #[error("No identities found up to wallet index {max_index}. Try a higher search range.")]
    NoWalletIdentitiesFound { max_index: u32, wallet_seed_hash: crate::model::wallet::WalletSeedHash },

    /// An identity-authentication key could not be derived without unlocking the
    /// wallet, and the caller asked not to prompt. The background identity sweep
    /// uses this to end its pass over a locked wallet, without a result, instead
    /// of popping a passphrase modal; the interactive search prompts instead.
    #[error("Unlock this wallet to search it for identities, then try again.")]
    AuthKeyUnlockRequired,

    /// A wallet identity search was started before the network could verify
    /// identity lookups.
    #[error(
        "Identities in this wallet cannot be searched yet. Connect to the wallet's network if needed, then search again once sync finishes."
    )]
    WalletIdentityDiscoveryNotReady,

    /// A wallet identity search was started before proofs were ready and the
    /// shared sync status showed no progress toward readiness.
    #[error(
        "Identities in this wallet cannot be searched yet. Make sure you are connected to the wallet's network, then search again once sync finishes."
    )]
    WalletIdentityDiscoverySyncStopped,

    /// The user cancelled a password prompt during a wallet identity scan.
    /// `stored` counts successful inserts or refreshes before cancellation.
    /// A failed store may have written the record before returning its error.
    #[error("{}", wallet_identity_discovery_cancelled_message(*.stored, *.unconfirmed_saves))]
    WalletIdentityDiscoveryCancelled {
        stored: u32,
        unconfirmed_saves: bool,
    },

    // ──────────────────────────────────────────────────────────────────────────
    // Key input validation errors
    // ──────────────────────────────────────────────────────────────────────────
    /// A raw private-key input string failed format validation. The model
    /// validator's `Display` is already a complete, actionable user sentence.
    #[error(transparent)]
    KeyInputValidationFailed(#[from] crate::model::key_input::KeyInputError),

    /// A supplied private key could not be verified against the identity's keys.
    #[error("{0} Please check the key and retry.")]
    IdentityKeyVerificationFailed(
        #[from] crate::backend_task::identity::KeyVerificationError,
    ),

    /// The identity's public keys could not be converted to the platform format.
    #[error("Could not process the identity keys. Please check your key configuration and retry.")]
    PublicKeyMapBuildFailed(#[from] crate::backend_task::identity::IdentityKeySpecError),

    /// The wallet-binding information for an identity could not be determined.
    #[error(
        "Could not read wallet information for this identity. Please check your wallet and retry."
    )]
    WalletInfoDeterminationFailed { detail: String },

    // ──────────────────────────────────────────────────────────────────────────
    // Voting / DPNS errors
    // ──────────────────────────────────────────────────────────────────────────
    /// A qualified identity does not have an associated voter identity.
    #[error(
        "The identity {identity_id} does not have a voting key. Please add a voting key to vote."
    )]
    NoVotingIdentity { identity_id: String },

    /// No open vote poll was found on Platform for the given DPNS name.
    ///
    /// Surfaced by the pre-flight existence check in `vote_on_dpns_name`,
    /// before any state transition is broadcast. Short-circuits a ~70 s
    /// retry chain that would otherwise expire with an opaque timeout.
    #[error(
        "The contested name \"{name}\" is not currently open for voting. It may have been resolved or may not exist. Refresh the contested names list and try again."
    )]
    VotePollNotFound { name: String },

    /// The masternode has used every vote allowed for a contested name.
    #[error(
        "This node has already cast the maximum {max_times_allowed} votes allowed for this contest and can't vote again. Choose another contest to vote on."
    )]
    MasternodeVoteLimitReached {
        times_already_voted: u16,
        max_times_allowed: u16,
        #[source]
        source_error: Box<SdkError>,
    },

    /// The identity does not have an authentication key required to sign documents.
    #[error(
        "This identity does not have a key for signing documents. Please add an authentication key."
    )]
    NoDocumentSigningKey,

    // ──────────────────────────────────────────────────────────────────────────
    // Wallet creation / import errors
    // ──────────────────────────────────────────────────────────────────────────
    /// The wallet has already been imported for this network. `alias` is the
    /// existing wallet's local name, `None` when it was never named.
    #[error("{}", wallet_already_imported_message(.alias.as_deref()))]
    WalletAlreadyImported { alias: Option<String> },

    /// A new wallet password is shorter than the persistent secret store's
    /// minimum and therefore could not be migrated to Tier-2 protection.
    #[error(
        "Wallet passwords must be at least {min} UTF-8 bytes after trimming. Pick a longer one and try again."
    )]
    WalletPasswordTooShort { min: u32 },

    /// A new wallet password is longer than the persistent secret store's
    /// ceiling, refused by the model pre-check before the vault was reached.
    ///
    /// Distinct from [`Self::PassphraseTooLong`], which is raised while reading
    /// or writing the vault and therefore carries recovery guidance and the
    /// upstream error as `#[source]`.
    #[error("This wallet password is too long. Pick a shorter password and try again.")]
    WalletPasswordTooLong { max: usize },

    /// Wallet key derivation failed during construction.
    #[error("Could not create the wallet. Key derivation failed — please try again.")]
    WalletKeyDerivationFailed {
        #[source]
        source: Box<dyn std::error::Error + Send + Sync>,
    },

    // ──────────────────────────────────────────────────────────────────────────
    // Shielded pool errors
    // ──────────────────────────────────────────────────────────────────────────
    /// A fund-moving shielded operation was requested from an interface mode
    /// that does not unlock experimental features.
    #[error(
        "Shielded operations need Expert view or higher. Switch your interface mode in Settings to use them."
    )]
    ShieldedOperationsRoleUnavailable,

    /// No unspent shielded notes are available.
    #[error("You have no shielded funds available. Please shield some credits first.")]
    ShieldedNoUnspentNotes {
        #[source]
        source: Box<platform_wallet::error::PlatformWalletError>,
    },

    /// Insufficient shielded balance to cover the requested amount.
    #[error(
        "Insufficient shielded balance: you have {available_dash} but need {required_dash}. Please shield more credits.",
        available_dash = format_credits_as_dash(*.available),
        required_dash = format_credits_as_dash(*.required)
    )]
    ShieldedInsufficientBalance {
        available: u64,
        required: u64,
        #[source]
        source: Box<platform_wallet::error::PlatformWalletError>,
    },

    #[error(
        "The withdrawal amount is too small. Enter at least {minimum_dash}.",
        minimum_dash = format_credits_as_dash(.source.minimum)
    )]
    ShieldedWithdrawalBelowMinimum {
        #[source]
        source: crate::model::validation::ShieldedWithdrawalAmountError,
    },

    /// The platform address was not found in the wallet's platform address info.
    #[error("The platform address could not be found in your wallet. Please refresh and retry.")]
    PlatformAddressNotFound,

    /// Failed to build a shielded state transition (shield, transfer, unshield, withdrawal).
    #[error("Could not build the shielded transaction. Please retry.")]
    ShieldedTransitionBuildFailed { detail: String },

    /// The shielded note witnesses are stale — the commitment tree changed since sync.
    #[error("Your wallet data is slightly outdated. Please wait a moment and try again.")]
    ShieldedAnchorMismatch { detail: String },

    /// The amount plus network fee exceeds the spendable shielded balance.
    #[error(
        "The amount plus the network fee ({fee_dash}) exceeds your available balance. Reduce the amount or add more funds.",
        fee_dash = format_credits_as_dash(*.fee)
    )]
    ShieldedFeeExceedsBalance {
        amount: u64,
        fee: u64,
        spendable: u64,
    },

    /// Failed to broadcast a shielded state transition.
    #[error(
        "Could not broadcast the shielded transaction. Please check your connection and retry."
    )]
    ShieldedBroadcastFailed {
        #[source]
        source: Box<dash_sdk::Error>,
    },

    /// The nonce used for a shielded transaction was stale. The wallet's cached
    /// nonce was behind Platform's expected nonce. Retrying will use the correct nonce.
    #[error(
        "The transaction used an outdated sequence number. Please retry — the wallet will use the correct number automatically."
    )]
    ShieldedNonceMismatch {
        #[source]
        source_error: Box<dash_sdk::Error>,
    },

    /// The address used for a shielded transaction does not have enough locked funds.
    #[error(
        "Not enough funds locked for this shielded transaction. \
         Available: {available_dash}, required: {required_dash}. \
         Try locking more funds first.",
        available_dash = format_credits_as_dash(*.available),
        required_dash = format_credits_as_dash(*.required)
    )]
    ShieldedAddressInsufficientFunds {
        available: u64,
        required: u64,
        #[source]
        source_error: Box<SdkError>,
    },

    /// The shielded pool does not have enough notes for an outgoing transaction.
    #[error(
        "This type of transaction is not available right now because the network needs more activity. Please try again later."
    )]
    ShieldedInsufficientPoolNotes {
        current_count: u64,
        minimum_required: u64,
        #[source]
        source_error: Box<dash_sdk::Error>,
    },

    /// Invalid recipient address for shielded transfer.
    #[error("The recipient shielded address is invalid. Please check the address and retry.")]
    ShieldedInvalidRecipientAddress,

    /// A shield from the Core wallet was asked for with a zero amount. The
    /// network fee would be paid while nothing asked for is shielded, so it is
    /// refused before any funds move.
    #[error("The amount to shield is zero. Enter an amount greater than zero and try again.")]
    ShieldedZeroAmount,

    /// Timed out waiting for asset lock proof during shield-from-asset-lock.
    #[error(
        "The funding transaction was not confirmed within 5 minutes. Please check your network connection and retry."
    )]
    ShieldedAssetLockTimeout,

    /// A shield-from-asset-lock was sent but its confirmation could not be
    /// verified. The funds may or may not have reached the shielded pool, so the
    /// operation must not report success — the locked Core funds are tied to a
    /// single-use asset lock that resumes the same shield on retry.
    #[error(
        "Your funds were sent to the shielded pool but the confirmation could not be verified. Wait a moment, then refresh your shielded balance before sending again."
    )]
    ShieldedConfirmationUnknown {
        #[source]
        source: Box<platform_wallet::error::PlatformWalletError>,
    },

    /// A shield-credits transition (platform address into the shielded pool) was
    /// broadcast but its confirmation could not be verified. The credits may or
    /// may not have reached the pool, so the operation must not report success.
    ///
    /// Populated by `map_shielded_op_error` when the upstream coordinator returns
    /// `ShieldedSpendUnconfirmed { operation: "shield", .. }`.
    #[error(
        "Your credits were sent to the shielded pool but the confirmation could not be verified. Wait a moment, then refresh your shielded balance before sending again."
    )]
    ShieldCreditsConfirmationUnknown {
        #[source]
        source: Box<platform_wallet::error::PlatformWalletError>,
    },

    /// A shielded transfer (pool to pool) was broadcast but its confirmation
    /// could not be verified. The notes may or may not have been spent, so the
    /// operation must not report success and the spent notes are left untouched —
    /// the next refresh reconciles spent notes against the network.
    ///
    /// Populated by `map_shielded_op_error` when the upstream coordinator returns
    /// `ShieldedSpendUnconfirmed { operation: "transfer", .. }`.
    #[error(
        "Your shielded transfer was sent but the confirmation could not be verified. Wait a moment, then refresh your shielded balance before sending again."
    )]
    ShieldedTransferConfirmationUnknown {
        #[source]
        source: Box<platform_wallet::error::PlatformWalletError>,
    },

    /// An unshield (pool to platform address) was broadcast but its confirmation
    /// could not be verified. The notes may or may not have been spent, so the
    /// operation must not report success and the spent notes are left untouched —
    /// the next refresh reconciles spent notes against the network.
    ///
    /// Populated by `map_shielded_op_error` when the upstream coordinator returns
    /// `ShieldedSpendUnconfirmed { operation: "unshield", .. }`.
    #[error(
        "Your unshield was sent but the confirmation could not be verified. Wait a moment, then refresh your shielded balance before sending again."
    )]
    UnshieldConfirmationUnknown {
        #[source]
        source: Box<platform_wallet::error::PlatformWalletError>,
    },

    /// A shielded withdrawal (pool to a Dash address) was broadcast but its
    /// confirmation could not be verified. The notes may or may not have been
    /// spent, so the operation must not report success and the spent notes are
    /// left untouched — the next refresh reconciles spent notes against the network.
    ///
    /// Populated by `map_shielded_op_error` when the upstream coordinator returns
    /// `ShieldedSpendUnconfirmed { operation: "withdraw", .. }`.
    #[error(
        "Your withdrawal was sent but the confirmation could not be verified. Wait a moment, then refresh your shielded balance before sending again."
    )]
    ShieldedWithdrawalConfirmationUnknown {
        #[source]
        source: Box<platform_wallet::error::PlatformWalletError>,
    },

    /// The upstream shielded coordinator has not been configured — either
    /// `configure_shielded` was not called during backend startup or the call
    /// failed. Restarting the application is the user-actionable path.
    #[error("The shielded pool is not available yet. Restart the application and try again.")]
    ShieldedNotConfigured,

    /// The per-network shielded balance file could not be opened during storage preparation.
    #[error(
        "The app could not open the shielded balance file at \"{path}\". \
        Your wallets and keys are still saved. \
        Check that your disk has free space and that the app can write to its data folder, then try again. \
        If it keeps failing and the file exists, first wait at least 15 minutes after your most recent shielded payment, transfer, unshield or withdrawal, including those to your own wallets, because this file also keeps the records of shielded operations that are still pending. \
        Then close the app and back up the file together with any matching files ending in -wal, -shm, or -journal, keeping their names. \
        Delete the file and those matching files manually. \
        Reopen the app, connect to the network and unlock your wallets if needed. \
        The app will create a new file and sync your shielded balances again. \
        Wait for the sync to finish, then check your shielded balances to confirm the rebuild. \
        Do not repeat a payment that arrived, and do not resend one you are unsure about based on the balance alone.",
        path = .path.display()
    )]
    ShieldedStoreOpenFailed {
        path: std::path::PathBuf,
        #[source]
        source: std::sync::Arc<platform_wallet::error::PlatformWalletError>,
    },

    /// A shielded operation was requested but this wallet's Orchard keys have
    /// not been bound. `bind_shielded` is triggered automatically on wallet
    /// unlock; this error surfaces when the operation races the bind (e.g. an
    /// MCP tool call immediately after a headless wallet load).
    #[error("Your shielded wallet is still loading. Unlock your wallet and try again.")]
    ShieldedNotBound,

    /// Failed to sync shielded notes from the platform.
    #[error(
        "Could not sync shielded notes from the platform. Please check your connection and retry."
    )]
    ShieldedSyncFailed(#[source] Box<SdkError>),

    /// Failed to persist a decrypted shielded note to the local sidecar.
    ///
    /// Surfaced before the commitment tree is advanced past the note's
    /// position, so the next sync re-scans and re-persists it rather than
    /// permanently skipping a spendable note.
    #[error(
        "Could not save a received shielded note. Please check available disk space and retry."
    )]
    ShieldedNotePersistFailed {
        #[source]
        source: rusqlite::Error,
    },

    /// The shielded transition fee could not be computed for the active
    /// protocol version.
    #[error(
        "Could not calculate the shielded transaction fee. Update to the latest version and retry."
    )]
    ShieldedFeeComputationFailed {
        #[source]
        source: Box<dash_sdk::dpp::ProtocolError>,
    },

    /// Reading the local shielded store (activity history or unspent notes)
    /// failed. The concrete store error is preserved as the source so `Debug`
    /// keeps the chain; `Display` stays user-facing.
    #[error("Could not read your shielded activity. Wait for the next sync and try again.")]
    ShieldedStoreReadFailed {
        #[source]
        source: platform_wallet::wallet::shielded::FileShieldedStoreError,
    },

    /// A shielded funding was resumed to a different shielded address than the
    /// one recorded when its asset lock was built. Upstream pays nobody and
    /// refuses the same request every time; only the recorded address works.
    /// The outpoint and both addresses stay in the source chain.
    ///
    /// Populated by `map_shielded_op_error` from
    /// `PlatformWalletError::AssetLockRecipientMismatch`.
    #[error(
        "These funds were already set aside for a different shielded address, so nothing was sent. Shield them to the address you chose the first time."
    )]
    ShieldedFundingRecipientMismatch {
        #[source]
        source: Box<platform_wallet::error::PlatformWalletError>,
    },

    /// An earlier identity-funded shielded payment is still unresolved, so the
    /// upstream coordinator refused to start this one. Nothing was built or
    /// broadcast; retrying immediately hits the same refusal.
    ///
    /// Populated by `map_shielded_op_error` from
    /// `PlatformWalletError::ShieldedIdentityDebitPending`.
    #[error(
        "An earlier shielded payment from identity {identity_id} has not finished yet, so this payment was not started. Wait for the earlier payment to complete, then try again."
    )]
    ShieldedIdentityDebitPending {
        identity_id: Identifier,
        #[source]
        source: Box<platform_wallet::error::PlatformWalletError>,
    },

    /// Durable shielded recovery data is damaged, so a pending payment cannot
    /// be identified or reconstructed safely. The upstream `reason` stays in
    /// the source chain (details/logs) and never reaches the message.
    ///
    /// The advised recourse is real: removing the wallet runs upstream
    /// `remove_wallet` → `unregister_wallet` → `purge_wallet`, which deletes
    /// the wallet's `shielded_pending_spends` rows (damaged guards included);
    /// re-importing then re-binds and re-syncs from chain.
    ///
    /// Populated by `map_shielded_op_error` from
    /// `PlatformWalletError::ShieldedRecoveryCorrupted`.
    #[error("{message}", message = shielded_recovery_corrupted_message(*.account_index))]
    ShieldedRecoveryCorrupted {
        account_index: Option<u32>,
        #[source]
        source: Box<platform_wallet::error::PlatformWalletError>,
    },

    /// An unresolved shielded payment needs viewing keys for an account that
    /// is not currently available. The upstream `reason` stays in the source
    /// chain (details/logs) and never reaches the message.
    ///
    /// Populated by `map_shielded_op_error` from
    /// `PlatformWalletError::ShieldedRecoveryKeysRequired`.
    #[error(
        "A pending shielded payment needs shielded account #{account_index}, which is not available right now. Unlock or restore the wallet that holds this account, then try again."
    )]
    ShieldedRecoveryKeysRequired {
        account_index: u32,
        #[source]
        source: Box<platform_wallet::error::PlatformWalletError>,
    },

    // ──────────────────────────────────────────────────────────────────────────
    // Network context errors
    // ──────────────────────────────────────────────────────────────────────────
    /// Creating a network context failed during a network switch.
    #[error("Could not connect to {network}. Check your network configuration and retry.")]
    NetworkContextCreationFailed {
        network: Network,
        #[source]
        source: Box<crate::context::NetworkContextError>,
    },

    /// No network context could be created at startup, so the app cannot open.
    /// `source` is why the saved network could not be set up.
    #[error(
        "Dash Evo Tool could not set up a connection to any Dash network. Check the network settings in the .env file in the app data folder, then restart the application."
    )]
    NoNetworkAvailable {
        #[source]
        source: Box<crate::context::NetworkContextError>,
    },

    /// A DAPI refresh completed after its network context was removed.
    #[error(
        "The node addresses could not be applied because the selected network changed. Select the network and retry."
    )]
    DapiConfigContextUnavailable { network: Network },

    // ──────────────────────────────────────────────────────────────────────────
    // Migration errors
    // ──────────────────────────────────────────────────────────────────────────
    /// Surfaced while the legacy-data upgrade or its best-effort DAPI refresh
    /// still owns the migration guard. The user can retry after a short wait.
    #[error("The storage update is still running. Please wait a moment and try again.")]
    WalletStorageNotReady,

    /// The legacy database is older than the direct storage update supports.
    /// Version diagnostics stay in the typed source and out of the banner text.
    #[error(
        "This saved data was created by a much older version of Dash Evo Tool and can't be upgraded directly. Please install Dash Evo Tool 0.9.3 first and open your data with it once, then upgrade to this version."
    )]
    SavedDataTooOld {
        #[source]
        source: std::sync::Arc<crate::backend_task::migration::MigrationError>,
    },

    /// The legacy database was written by a newer build than this one.
    #[error(
        "Your saved data was created by a newer version of Dash Evo Tool. Update to the latest version to open it."
    )]
    SavedDataTooNew {
        #[source]
        source: std::sync::Arc<crate::backend_task::migration::MigrationError>,
    },

    /// The post-unwire data migration failed. The user is asked to
    /// restart so the migration can re-attempt cleanly — legacy
    /// `data.db` rows are left intact.
    ///
    /// Wrapped as `Arc<MigrationError>` so the typed error chain can be
    /// shared with the `MigrationState::Failed` UI banner state without
    /// re-cloning the (non-`Clone`) `MigrationError` source.
    #[error("The storage update could not finish. Please restart the application to try again.")]
    MigrationFailed {
        #[source]
        source: std::sync::Arc<crate::backend_task::migration::MigrationError>,
    },

    /// A standalone process found password-protected data whose storage update
    /// requires the desktop application's interactive password prompt.
    #[error(
        "Open the Dash Evo Tool desktop app once to finish the storage update, then try again."
    )]
    StorageUpdateNeedsDesktop {
        #[source]
        source: std::sync::Arc<crate::backend_task::migration::MigrationError>,
    },

    /// A non-interactive storage update was given a wallet password that does
    /// not open every password-protected wallet. No wallet is skipped on the
    /// user's behalf, so the update stays unfinished until it is retried with
    /// the right password or finished in the desktop app.
    #[error(
        "The password does not open every password-protected wallet. Check the password and try again, or open the Dash Evo Tool desktop app to finish the storage update."
    )]
    StorageUpdatePasswordRejected {
        #[source]
        source: std::sync::Arc<crate::backend_task::migration::MigrationError>,
    },

    /// An HD wallet seed envelope decoded cleanly but its plaintext
    /// length is not the expected 64 bytes. Surfaced when the cold-boot
    /// hydration path would otherwise have silently degraded the
    /// wallet to a closed state — now the user sees which wallet is
    /// affected and why.
    #[error(
        "The wallet \"{wallet_label}\" could not be opened because its saved seed is the wrong size. Restore it from your recovery words to keep using it."
    )]
    SeedLengthInvalid {
        /// Display alias for the affected wallet, or a fallback hex
        /// prefix of the seed hash when no alias has been set.
        wallet_label: String,
        /// Length of the decoded seed blob in bytes.
        got: u32,
        /// Length the loader expected.
        expected: u32,
    },

    /// An imported single-key entry is passphrase-protected and a
    /// non-interactive caller tried to sign it directly. Interactive
    /// signing routes through the JIT chokepoint
    /// (`WalletBackend::sign_single_key`), which prompts for the passphrase
    /// and decrypts just-in-time; this variant is the typed signal for
    /// callers that have no prompt.
    #[error("Enter the passphrase you set for the imported key {addr} to continue.")]
    SingleKeyPassphraseRequired {
        /// Base58 P2PKH address of the imported key — allowed in
        /// user-facing copy per CLAUDE.md rule 6 as an opaque-but-
        /// copyable handle.
        addr: String,
    },

    /// The passphrase the user supplied does not decrypt the stored
    /// single-key entry. No upstream error is preserved — AES-GCM's
    /// authentication failure carries no useful diagnostic.
    #[error("That passphrase is not correct. Try again.")]
    SingleKeyPassphraseIncorrect,

    /// The passphrase the user supplied is shorter than the configured
    /// minimum. Fail-fast at the import dialog so the user picks a
    /// stronger value before the key is encrypted.
    #[error("Passphrases must be at least {min} characters. Pick a longer one and try again.")]
    SingleKeyPassphraseTooShort { min: u32 },

    /// The imported-key passphrase is longer than the vault's ceiling and was
    /// refused before the key was sealed.
    #[error("This key passphrase is too long. Pick a shorter passphrase and try again.")]
    SingleKeyPassphraseTooLong { max: usize },

    /// The identity-key protection password is longer than the vault's
    /// ceiling and was refused before the keys were sealed.
    #[error("This identity password is too long. Pick a shorter password and try again.")]
    IdentityKeyPasswordTooLong { max: usize },

    /// The "Passphrase" and "Confirm passphrase" fields in the import
    /// dialog did not match. Caught client-side; this variant exists so
    /// the validation message has a typed home rather than being a UI
    /// string literal.
    #[error("The two passphrases do not match. Type them again carefully.")]
    SingleKeyPassphraseMismatch,

    /// Encrypting or decrypting an imported-key entry with the
    /// user-supplied passphrase failed for a reason other than a wrong
    /// passphrase — typically an AES-GCM library error during key
    /// derivation. Fieldless: the upstream `String` carries no useful
    /// typed diagnostic, and storing the message would conflict with
    /// the no-user-strings-in-variants rule (CLAUDE.md rule 7). The
    /// callsite logs the detail before constructing this variant.
    #[error(
        "Could not protect this imported key with a passphrase. Try again, or import it without a passphrase for now."
    )]
    SingleKeyCryptoFailure,

    /// Raw ECDSA signing with an imported single key failed inside the JIT
    /// signer. Distinct from [`Self::SingleKeyCryptoFailure`] (which covers
    /// passphrase encrypt/decrypt): this carries the typed signer cause so the
    /// failing digest / secret-kind mismatch is preserved in `Debug` and logs.
    #[error("Could not sign with this imported key. Please try again.")]
    SingleKeySignFailed {
        #[source]
        source: crate::wallet_backend::DetSignerError,
    },

    /// A protected single-key restore (T-SK-03) was requested for an
    /// address that is not present as an un-restored `uses_password=1`
    /// row in the legacy table — it was already restored, never existed,
    /// or belongs to another network. Fieldless: no upstream error and,
    /// by design, never any secret.
    #[error(
        "This imported key is no longer waiting to be restored. It may already be available — check your imported keys."
    )]
    ProtectedSingleKeyRestoreTargetMissing,

    /// The user dismissed the just-in-time passphrase prompt (Cancel / X /
    /// Escape / click-outside), or no interactive prompt was available
    /// (headless / MCP). The operation aborts cleanly — nothing was
    /// decrypted, signed, or persisted. Fieldless: cancellation carries
    /// no upstream diagnostic and, by design, never any secret.
    #[error("You cancelled. Nothing was changed. Try the action again when you're ready.")]
    SecretPromptCancelled,

    /// The stored secret for a just-in-time scope could not be decrypted
    /// for a reason other than a wrong passphrase — typically an AES-GCM
    /// library error during key derivation or a malformed envelope. The
    /// callsite logs the typed detail before constructing this variant;
    /// no secret or raw error string is stored here (CLAUDE.md rule 7).
    #[error(
        "Could not unlock this wallet. Try again; if it persists, restore the wallet from its recovery phrase."
    )]
    SecretDecryptFailed,

    /// The passphrase the user supplied does not decrypt the stored HD
    /// wallet seed. The just-in-time chokepoint catches this inside its
    /// re-ask loop and re-prompts; it only surfaces to the UI when the
    /// re-ask itself is cancelled. No upstream error is preserved —
    /// AES-GCM's authentication failure carries no useful diagnostic.
    #[error("That passphrase is not correct. Try again.")]
    HdPassphraseIncorrect,

    /// A secret was needed but no interactive prompt is available in this
    /// context — the operation ran headless (MCP / CLI), where there is no
    /// window to ask for a passphrase. Per the Q-HEADLESS security ruling
    /// there is no environment-variable or flag fallback for a signing
    /// passphrase, so the operation cannot proceed here. Only the storage
    /// update accepts a password non-interactively (`app_storage_update`),
    /// and it does not go through this path. Fieldless: this
    /// carries no upstream diagnostic and, by design, never any secret.
    #[error(
        "This wallet is protected by a passphrase, which can only be entered in the app window. Open Dash Evo Tool and run this action there."
    )]
    SecretPromptUnavailable,
}

/// Message for a data folder or database the app is not allowed to change.
const DATA_FOLDER_ACCESS_DENIED: &str = "Dash Evo Tool is not allowed to change its data folder. Make sure the folder is not on a read-only disk and that you have permission to change it, then restart the application.";

impl TaskError {
    /// Whether another SQLite connection is blocking the lineage check.
    pub(crate) fn is_wallet_data_check_in_use(&self) -> bool {
        matches!(
            self,
            Self::WalletDataCheckFailed { source, .. }
                if StorageFailure::in_chain(source) == Some(StorageFailure::InUse)
        )
    }

    /// A failure to open or prepare the app database at `path`: read-only,
    /// permission and access-refused codes get [`Self::DatabaseAccessDenied`],
    /// the rest, and a directory in the file's place, [`Self::Database`].
    pub fn from_database_open_error(source: rusqlite::Error, path: &std::path::Path) -> Self {
        use rusqlite::{ErrorCode, ffi};
        let is_dir = matches!(&source, rusqlite::Error::SqliteFailure(e, _)
            if e.extended_code == ffi::SQLITE_CANTOPEN_ISDIR);
        if is_dir || path.is_dir() {
            return Self::Database { source };
        }
        match source.sqlite_error_code() {
            Some(
                ErrorCode::ReadOnly
                | ErrorCode::CannotOpen
                | ErrorCode::PermissionDenied
                | ErrorCode::AuthorizationForStatementDenied,
            ) => Self::DatabaseAccessDenied { source },
            _ => Self::Database { source },
        }
    }

    /// A failure to prepare the app data folder, with advice for its step and
    /// kind: access problems, a full disk, no home folder, a file in the
    /// folder's place, or [`Self::DataFolderSetupFailed`] for anything else.
    /// Every variant keeps the failed step as source.
    pub fn from_prepare_environment_error(source: crate::boot::PrepareEnvironmentError) -> Self {
        use crate::boot::PrepareEnvironmentError as Step;
        use std::io::ErrorKind;
        match StorageFailure::of_io(source.io_error()) {
            Some(StorageFailure::AccessDenied) => return Self::DataFolderAccessDenied { source },
            Some(StorageFailure::Full) => return Self::DataFolderDiskFull { source },
            _ => {}
        }
        match &source {
            Step::Locate { .. } => Self::DataFolderNotFound { source },
            // Windows reports a file above the folder as `AlreadyExists` too,
            // so the folder's own path is checked before it is named.
            Step::CreateDataFolder { path, source: io }
                if matches!(
                    io.kind(),
                    ErrorKind::InvalidInput | ErrorKind::AlreadyExists
                ) && crate::app_dir::is_occupied_by_non_folder(path) =>
            {
                Self::DataFolderNotADirectory {
                    path: path.clone(),
                    source,
                }
            }
            Step::CreateDataFolder { path, .. } | Step::WriteSettingsFile { path, .. } => {
                Self::DataFolderSetupFailed {
                    path: path.clone(),
                    source,
                }
            }
        }
    }

    /// Reclassifies SDK reachability failures when every configured DAPI address is exhausted.
    pub(crate) fn contextualize_dapi_availability(
        self,
        availability: DapiAddressAvailability,
    ) -> Self {
        if !availability.all_configured_addresses_are_exhausted()
            || self.is_dapi_availability_contextualized()
            || !self.contains_dapi_reachability_failure()
        {
            return self;
        }

        match self {
            Self::WalletDataClearIncomplete {
                failed,
                first_error,
            } => Self::WalletDataClearIncomplete {
                failed,
                first_error: Box::new((*first_error).contextualize_dapi_availability(availability)),
            },
            Self::IdentityKeyAddedButNotSaved { source } => Self::IdentityKeyAddedButNotSaved {
                source: Box::new((*source).contextualize_dapi_availability(availability)),
            },
            Self::KeyLimitsRaisedButBalanceNotRefreshed { source } => {
                Self::KeyLimitsRaisedButBalanceNotRefreshed {
                    source: source.map(|source| {
                        Box::new((*source).contextualize_dapi_availability(availability))
                    }),
                }
            }
            Self::DerivedIdentityKeyAddedButNotSaved { source } => {
                Self::DerivedIdentityKeyAddedButNotSaved {
                    source: Box::new((*source).contextualize_dapi_availability(availability)),
                }
            }
            Self::ScheduledVoteRejected { source } => {
                Self::ScheduledVoteAllAddressesExhausted { source }
            }
            Self::ScheduledVoteSweepFailed { network, source } => {
                Self::ScheduledVoteSweepAllAddressesExhausted { network, source }
            }
            Self::DashPayContactInfoActionFailed {
                identity_id,
                contact_id,
                source,
            } => Self::DashPayContactInfoActionFailed {
                identity_id,
                contact_id,
                source: Box::new((*source).contextualize_dapi_availability(availability)),
            },
            Self::DashPayContactRequestActionFailed { request_id, source } => {
                Self::DashPayContactRequestActionFailed {
                    request_id,
                    source: Box::new((*source).contextualize_dapi_availability(availability)),
                }
            }
            Self::WalletRegistrationFlightFailed { source } => {
                Self::WalletRegistrationFlightFailed {
                    source: source.contextualize_shared_dapi_availability(availability),
                }
            }
            other => Self::DapiAllAddressesExhausted {
                source: std::sync::Arc::new(other),
            },
        }
    }

    pub(crate) fn contextualize_shared_dapi_availability(
        self: std::sync::Arc<Self>,
        availability: DapiAddressAvailability,
    ) -> std::sync::Arc<Self> {
        if !availability.all_configured_addresses_are_exhausted()
            || self.is_dapi_availability_contextualized()
            || !self.contains_dapi_reachability_failure()
        {
            return self;
        }

        std::sync::Arc::new(Self::DapiAllAddressesExhausted { source: self })
    }

    fn is_dapi_availability_contextualized(&self) -> bool {
        matches!(
            self,
            Self::DapiAllAddressesExhausted { .. }
                | Self::ScheduledVoteAllAddressesExhausted { .. }
                | Self::ScheduledVoteSweepAllAddressesExhausted { .. }
        )
    }

    pub(crate) fn contains_dapi_reachability_failure(&self) -> bool {
        let mut current: Option<&(dyn std::error::Error + 'static)> = Some(self);

        while let Some(error) = current {
            if let Some(task_error) = error.downcast_ref::<Self>()
                && matches!(
                    task_error,
                    Self::DapiUnavailable { .. }
                        | Self::DapiInvalidCertificate { .. }
                        | Self::DapiTimeout { .. }
                        | Self::DapiConnectionRefused { .. }
                        | Self::DapiNoAddresses { .. }
                )
            {
                return true;
            }

            if let Some(task_error) = error.downcast_ref::<Box<Self>>()
                && task_error.contains_dapi_reachability_failure()
            {
                return true;
            }

            if let Some(task_error) = error.downcast_ref::<std::sync::Arc<Self>>()
                && task_error.contains_dapi_reachability_failure()
            {
                return true;
            }

            if let Some(sdk_error) = error.downcast_ref::<SdkError>()
                && sdk_error_is_dapi_reachability_failure(sdk_error)
            {
                return true;
            }

            current = error.source();
        }

        false
    }

    /// Map a wallet-storage open failure to the right user-facing variant.
    ///
    /// Five storage failures get honest, distinct copy; everything else keeps
    /// the generic disk/IO message:
    ///
    /// - A forward-version database (written by a newer build, schema beyond
    ///   what this binary applies) is surfaced as [`Self::WalletDataTooNew`] so
    ///   the banner tells the user to update the app — the only thing that
    ///   fixes it.
    /// - A divergent migration history (e.g. a database written under an
    ///   earlier, incompatible storage layout that this build's migrations
    ///   cannot reconcile) is surfaced as [`Self::WalletDataIncompatible`] so
    ///   the banner tells the user to back up keys and set the databases aside
    ///   while keeping the vault — freeing disk space or restarting never
    ///   resolves a structural mismatch.
    /// - A migration blocked by another SQLite writer is surfaced as
    ///   [`Self::WalletStorageInUse`] so the user can close the competing
    ///   process and retry instead of following incompatible-data recovery.
    /// - A migration refused by file permissions or a read-only disk is
    ///   surfaced as [`Self::WalletStorageAccessDenied`] so the user fixes
    ///   the folder instead of setting the databases aside.
    /// - A migration that failed on a recoverable resource (disk full, OS I/O
    ///   failure, out of memory) and every other storage failure keep the
    ///   generic, retryable disk/IO copy via [`Self::WalletStorage`].
    ///
    /// Discrimination is on the typed upstream variant
    /// (`WalletStorageError::SchemaVersionUnsupported` /
    /// `WalletStorageError::Migration`)
    /// and the typed migration source chain, never on `Display` text.
    pub fn from_wallet_storage_open_error(
        source: platform_wallet_storage::WalletStorageError,
    ) -> Self {
        match source {
            platform_wallet_storage::WalletStorageError::SchemaVersionUnsupported {
                found,
                max_supported,
            } => Self::WalletDataTooNew {
                found,
                max_supported,
            },
            other @ platform_wallet_storage::WalletStorageError::Migration(_)
                if Self::wallet_storage_error_is_in_use(&other) =>
            {
                Self::WalletStorageInUse {
                    source: other.into(),
                }
            }
            other @ platform_wallet_storage::WalletStorageError::Migration(_)
                if Self::wallet_storage_error_is_resource_exhausted(&other) =>
            {
                Self::WalletStorage {
                    source: other.into(),
                }
            }
            other @ platform_wallet_storage::WalletStorageError::Migration(_)
                if Self::wallet_storage_error_is_access_denied(&other) =>
            {
                Self::WalletStorageAccessDenied {
                    source: other.into(),
                }
            }
            other @ platform_wallet_storage::WalletStorageError::Migration(_) => {
                Self::WalletDataIncompatible {
                    source: other.into(),
                }
            }
            other => Self::WalletStorage {
                source: other.into(),
            },
        }
    }

    fn wallet_storage_error_is_in_use(
        source: &platform_wallet_storage::WalletStorageError,
    ) -> bool {
        StorageFailure::in_chain(source) == Some(StorageFailure::InUse)
    }

    /// A migration that ran out of disk space, hit an OS I/O failure or ran
    /// out of memory is recoverable by freeing the resource and retrying, so
    /// it must not get the terminal incompatible-data guidance.
    fn wallet_storage_error_is_resource_exhausted(
        source: &platform_wallet_storage::WalletStorageError,
    ) -> bool {
        StorageFailure::in_chain(source)
            .is_some_and(|failure| failure.is_retryable() && failure != StorageFailure::InUse)
    }

    /// File permissions or a read-only disk blocked the migration. Uses the
    /// shared [`StorageFailure`] policy for SQLite codes and OS error kinds alike.
    fn wallet_storage_error_is_access_denied(
        source: &platform_wallet_storage::WalletStorageError,
    ) -> bool {
        StorageFailure::in_chain(source) == Some(StorageFailure::AccessDenied)
    }

    /// Returns `true` when this is a [`Self::SecretStore`] open failure caused
    /// specifically by a vault passphrase mismatch
    /// ([`SecretStoreError::WrongPassphrase`]).
    ///
    /// The GUI boot path opens the vault keyless; a vault an older build wrote
    /// with a real passphrase fails that open with `WrongPassphrase`. The boot
    /// seam matches on this (never on `Display` text) to fall through to a
    /// passphrase prompt instead of aborting startup. Every other secret-store
    /// failure — corruption, permissions, a held lock — stays fatal.
    ///
    /// [`SecretStoreError::WrongPassphrase`]: platform_wallet_storage::secrets::SecretStoreError::WrongPassphrase
    pub fn is_secret_store_wrong_passphrase(&self) -> bool {
        use platform_wallet_storage::secrets::SecretStoreError;
        matches!(
            self,
            Self::SecretStore { source } if matches!(**source, SecretStoreError::WrongPassphrase)
        )
    }

    /// Whether a keyed boot open can recover by keeping the unlock prompt
    /// visible. An overlong entry is user-correctable just like a wrong one;
    /// storage corruption and other failures remain fatal.
    pub fn is_recoverable_secret_store_passphrase_error(&self) -> bool {
        self.is_secret_store_wrong_passphrase() || matches!(self, Self::PassphraseTooLong { .. })
    }
}

/// Wrap a vault failure in its caller's class variant, except the
/// passphrase-length refusal, which becomes [`TaskError::PassphraseTooLong`],
/// and denied or read-only vault I/O, which becomes
/// [`TaskError::SecretStoreAccessDenied`], whichever class hit it.
///
/// The class variants exist to give each secret kind its own banner copy, and
/// that is right for a storage failure. It is wrong for an over-long password:
/// the cause and the fix are identical for a seed, an imported key and an
/// identity key alike, and the class copy would send the user to check disk
/// space instead of shortening the password.
pub(crate) fn vault_error(
    source: platform_wallet_storage::secrets::SecretStoreError,
    class: impl FnOnce(Box<platform_wallet_storage::secrets::SecretStoreError>) -> TaskError,
) -> TaskError {
    use platform_wallet_storage::secrets::SecretStoreError;
    match source {
        // `max` is `usize`, so binding it here copies rather than moves `source`.
        SecretStoreError::PassphraseTooLong { max, .. } => TaskError::PassphraseTooLong {
            max,
            source: Box::new(source),
        },
        SecretStoreError::Io(ref io)
            if StorageFailure::of_io(&io.source) == Some(StorageFailure::AccessDenied) =>
        {
            TaskError::SecretStoreAccessDenied {
                source: Box::new(source),
            }
        }
        source => class(Box::new(source)),
    }
}

/// User-facing text for [`TaskError::ShieldedRecoveryCorrupted`]. Upstream
/// reports the account only when the damaged record identifies one, so each
/// case gets its own complete sentence rather than a spliced fragment.
fn shielded_recovery_corrupted_message(account_index: Option<u32>) -> String {
    match account_index {
        Some(account_index) => format!(
            "Saved recovery data for shielded account #{account_index} is damaged, so a pending payment cannot be checked safely. Make sure you have this wallet's recovery phrase, remove the wallet, then import it again with that phrase."
        ),
        None => "Saved recovery data for your shielded funds is damaged, so a pending payment cannot be checked safely. Make sure you have this wallet's recovery phrase, remove the wallet, then import it again with that phrase.".to_string(),
    }
}

/// Escapes control characters in a token name for safe display in error messages.
fn escape_token_name(name: &str) -> String {
    name.chars().filter(|c| !c.is_control()).collect()
}

/// Returns `true` when a `dashcore_rpc::Error` wraps an HTTP 401 response,
/// indicating the RPC server rejected the supplied credentials.
pub fn is_rpc_auth_error(e: &dashcore_rpc::Error) -> bool {
    if let dashcore_rpc::Error::JsonRpc(dashcore_rpc::jsonrpc::error::Error::Transport(boxed)) = e
        && let Some(dashcore_rpc::jsonrpc::simple_http::Error::HttpErrorCode(401)) =
            boxed.downcast_ref::<dashcore_rpc::jsonrpc::simple_http::Error>()
    {
        return true;
    }
    false
}

/// Returns `true` when the RPC error indicates a transport-level connection
/// failure (refused, reset, timeout) as opposed to a protocol-level error.
/// Excludes HTTP status code errors (like 401) which are auth, not connection.
pub fn is_rpc_connection_error(e: &dashcore_rpc::Error) -> bool {
    if let dashcore_rpc::Error::JsonRpc(dashcore_rpc::jsonrpc::error::Error::Transport(boxed)) = e
        && let Some(http_err) = boxed.downcast_ref::<dashcore_rpc::jsonrpc::simple_http::Error>()
    {
        return matches!(
            http_err,
            dashcore_rpc::jsonrpc::simple_http::Error::SocketError(_)
        );
    }
    false
}

/// Extracts the consensus error carried by an SDK error, whether it arrived as a
/// broadcast-rejection cause or a direct protocol consensus error.
pub fn consensus_cause(error: &SdkError) -> Option<&ConsensusError> {
    match error {
        SdkError::StateTransitionBroadcastError(broadcast_err) => broadcast_err.cause.as_ref(),
        SdkError::Protocol(ProtocolError::ConsensusError(ce)) => Some(ce.as_ref()),
        _ => None,
    }
}

/// Returns `true` when the SDK error indicates an invalid instant asset lock
/// proof signature — the structured equivalent of the old string-matching
/// on `"Instant lock proof signature is invalid"`.
pub fn is_instant_lock_proof_invalid(error: &SdkError) -> bool {
    matches!(
        consensus_cause(error),
        Some(ConsensusError::BasicError(
            BasicError::InvalidInstantAssetLockProofSignatureError(_),
        ))
    )
}

/// Marker the upstream proof layer emits when a queried GroveDB subtree has
/// never been written. It originates as a merk `CorruptedCodeExecution`
/// (`"Cannot create proof for empty tree"`) and is carried verbatim into the
/// proof-error leaf string — the only signal the upstream exposes for this
/// case.
const EMPTY_TREE_PROOF_MARKER: &str = "empty tree";

/// Returns `true` when the SDK error is a proof-verification failure caused by
/// a never-written GroveDB subtree (an "empty tree").
///
/// A wallet that has never received platform credits has no balance subtree to
/// prove against, so an address-balance sync returns this rather than real
/// data — the expected first-sync state, not an error.
///
/// Upstream exposes no typed variant for this case: the leaf message lives in a
/// `String` field of the proof-error types. This narrows the match to the two
/// proof-carrying `SdkError` variants and inspects only their leaf string, so a
/// stray "empty tree" substring elsewhere in an unrelated error chain cannot
/// trigger a false positive. Replace with a structural match once the proof
/// layer gains a typed empty-tree variant.
pub fn is_empty_tree_proof(error: &SdkError) -> bool {
    fn proof_verifier_leaf(error: &dash_sdk::ProofVerifierError) -> Option<&str> {
        match error {
            dash_sdk::ProofVerifierError::GroveDBError { error, .. }
            | dash_sdk::ProofVerifierError::DriveError { error }
            | dash_sdk::ProofVerifierError::ProtocolError { error } => Some(error.as_str()),
            _ => None,
        }
    }

    use dash_sdk::drive::error::proof::ProofError;
    let leaf = match error {
        SdkError::Proof(proof_err) => proof_verifier_leaf(proof_err),
        SdkError::DriveProofError(
            ProofError::CorruptedProof(detail)
            | ProofError::IncorrectProof(detail)
            | ProofError::UnexpectedResultProof(detail),
            ..,
        ) => Some(detail.as_str()),
        _ => None,
    };

    leaf.is_some_and(|s| s.to_lowercase().contains(EMPTY_TREE_PROOF_MARKER))
}

// TODO: workaround — replace with a typed shielded-build error or a local
// amount-plus-fee pre-check when the SDK exposes one (see issue #714).

/// Parse the "amount + fee exceeds spendable" pattern from DPP builder errors.
///
/// Matches strings like:
///   "unshield amount 188000000000 + fee 180841600 = ... exceeds total spendable value 188000000000"
///   "transfer amount X + fee Y = Z exceeds total spendable value W"
///   "withdrawal amount X + fee Y = Z exceeds total spendable value W"
///
/// Returns `(amount, fee, spendable)` on match.
fn parse_fee_exceeds_spendable(detail: &str) -> Option<(u64, u64, u64)> {
    const AMOUNT_MARKER: &str = "amount ";
    const FEE_MARKER: &str = "fee ";
    const SPENDABLE_MARKER: &str = "exceeds total spendable value ";

    // Pattern: "{type} amount {A} + fee {F} = {sum} exceeds total spendable value {S}"
    let amount_start = detail.find(AMOUNT_MARKER)? + AMOUNT_MARKER.len();
    let amount_end = detail[amount_start..].find(' ')? + amount_start;
    let amount: u64 = detail[amount_start..amount_end].parse().ok()?;

    let fee_marker = detail.find(FEE_MARKER)?;
    let fee_start = fee_marker + FEE_MARKER.len();
    let fee_end = detail[fee_start..].find(' ')? + fee_start;
    let fee: u64 = detail[fee_start..fee_end].parse().ok()?;

    let spendable_marker = detail.find(SPENDABLE_MARKER)?;
    let spendable_start = spendable_marker + SPENDABLE_MARKER.len();
    let spendable: u64 = detail[spendable_start..].trim().parse().ok()?;

    Some((amount, fee, spendable))
}

/// Refuse a wallet funding the network would reject for not covering its fee.
///
/// Call before any wallet work: by the time the network reports such a refusal
/// the funds have already left the wallet. A minimum that could not be read
/// refuses the amount rather than letting it through. Pure — no I/O.
pub(crate) fn ensure_funding_covers_network_fee(
    amount_duffs: u64,
    minimum_duffs: Result<u64, Box<ProtocolError>>,
) -> Result<(), TaskError> {
    let minimum_duffs = minimum_duffs.map_err(|e| TaskError::AssetLockNetworkFeeUnavailable {
        source_error: Box::new(SdkError::Protocol(*e)),
    })?;
    validate_asset_lock_minimum(amount_duffs, minimum_duffs).map_err(|e| {
        TaskError::AssetLockAmountBelowNetworkFee {
            amount_duffs,
            minimum_duffs: e.minimum_amount_duffs,
        }
    })
}

/// [`ensure_funding_covers_network_fee`] for the funding transaction at
/// `out_point`, when the wallet tracks it; one it does not track is left for
/// the operation to report. Only the amount the transaction was created with
/// is known here, not what an earlier use left of it, so passing does not
/// promise that the network accepts it. Pure — no I/O.
pub(crate) fn ensure_existing_funding_covers_network_fee(
    tracked: &[TrackedAssetLock],
    out_point: &dashcore::OutPoint,
    minimum_duffs: Result<u64, Box<ProtocolError>>,
) -> Result<(), TaskError> {
    let Some(lock) = tracked.iter().find(|lock| lock.out_point == *out_point) else {
        return Ok(());
    };
    match ensure_funding_covers_network_fee(lock.amount, minimum_duffs) {
        Err(TaskError::AssetLockAmountBelowNetworkFee {
            amount_duffs,
            minimum_duffs,
        }) => Err(TaskError::ExistingFundingBelowNetworkFee {
            amount_duffs,
            minimum_duffs,
        }),
        other => other,
    }
}

/// The saved funding transaction of an earlier top-up of `identity_id` that is
/// not used up, if the wallet holds one: it records that identity, or is bound
/// to `owner_slot` when this is the identity's own wallet, and can still be
/// resumed (a used one, or one recovered as used, cannot). One below the
/// network fee minimum `minimum_duffs` can never pay, so it is skipped; with
/// the minimum unknown, none is. A new funding for the same top-up must wait
/// for it. Pure — no I/O.
pub(crate) fn unresolved_top_up_funding(
    tracked: &[TrackedAssetLock],
    identity_id: dash_sdk::platform::Identifier,
    owner_slot: Option<u32>,
    minimum_duffs: Option<u64>,
) -> Option<dashcore::OutPoint> {
    use platform_wallet::AssetLockFundingType;
    tracked
        .iter()
        .find(|lock| {
            lock.status.is_resumable()
                && minimum_duffs
                    .is_none_or(|minimum| validate_asset_lock_minimum(lock.amount, minimum).is_ok())
                && match lock.funding_type {
                    AssetLockFundingType::IdentityTopUpNotBound => {
                        lock.identity_recipient == Some(identity_id)
                    }
                    AssetLockFundingType::IdentityTopUp => owner_slot == Some(lock.identity_index),
                    _ => false,
                }
        })
        .map(|lock| lock.out_point)
}

/// The first wallet among `wallets` (each with its tracked locks) that holds an
/// unfinished saved funding for `identity_id`, with its outpoint; `owner` is
/// the identity's wallet link, whose slot only its own wallet's bound funding
/// can match. Whoever pays, the funding is the one to resume. Pure — no I/O.
pub(crate) fn unresolved_top_up_funding_in(
    wallets: &[(crate::model::wallet::WalletSeedHash, Vec<TrackedAssetLock>)],
    identity_id: dash_sdk::platform::Identifier,
    owner: Option<(crate::model::wallet::WalletSeedHash, u32)>,
    minimum_duffs: Option<u64>,
) -> Option<(crate::model::wallet::WalletSeedHash, dashcore::OutPoint)> {
    wallets.iter().find_map(|(wallet, tracked)| {
        unresolved_top_up_funding(
            tracked,
            identity_id,
            own_identity_slot(owner, wallet),
            minimum_duffs,
        )
        .map(|out_point| (*wallet, out_point))
    })
}

/// The wallet slot an identity's saved funding must be bound to when `paying`
/// funds its top-up: its own slot if `paying` holds the identity, none for an
/// identity of another wallet (which only index-less funding can pay). Pure.
pub(crate) fn own_identity_slot(
    link: Option<(crate::model::wallet::WalletSeedHash, u32)>,
    paying: &crate::model::wallet::WalletSeedHash,
) -> Option<u32> {
    link.filter(|(owner, _)| owner == paying)
        .map(|(_, slot)| slot)
}

/// Refuse, before any secret is opened, a saved funding transaction that cannot
/// top up `identity_id`, as the wallet would refuse it after the unlock: one
/// saved for another purpose, or bound to another wallet identity slot than
/// `wallet_index` (`None` for an identity outside the wallet); an index-less
/// one that records another identity, or none (it was recovered from the chain
/// or saved by an older version). An outpoint the wallet does not track passes
/// here and is refused later. Pure — no I/O.
pub(crate) fn ensure_existing_funding_pays_identity(
    tracked: &[TrackedAssetLock],
    out_point: &dashcore::OutPoint,
    identity_id: dash_sdk::platform::Identifier,
    wallet_index: Option<u32>,
) -> Result<(), TaskError> {
    use platform_wallet::AssetLockFundingType;
    use platform_wallet::error::PlatformWalletError as P;
    let Some(lock) = tracked.iter().find(|lock| lock.out_point == *out_point) else {
        return Ok(());
    };
    match lock.funding_type {
        AssetLockFundingType::IdentityTopUp if wallet_index == Some(lock.identity_index) => Ok(()),
        AssetLockFundingType::IdentityTopUpNotBound => match lock.identity_recipient {
            None => Err(TaskError::AssetLockWithoutIdentity {
                source: Box::new(P::AssetLockRecipientUnknown(*out_point)),
            }),
            Some(recorded) if recorded == identity_id => Ok(()),
            Some(recorded) => Err(TaskError::AssetLockForAnotherIdentity {
                source: Box::new(P::AssetLockIdentityRecipientMismatch {
                    out_point: *out_point,
                    recorded,
                    requested: identity_id,
                }),
            }),
        },
        funding_type => Err(TaskError::AssetLockForAnotherIdentity {
            source: Box::new(P::AssetLockFundingMismatch {
                out_point: *out_point,
                expected_funding_type: AssetLockFundingType::IdentityTopUp,
                expected_identity_index: wallet_index.unwrap_or_default(),
                actual_funding_type: funding_type,
                actual_identity_index: lock.identity_index,
            }),
        }),
    }
}

/// Construct the appropriate `TaskError` for a shielded transition build failure.
///
/// Parses the error string for known patterns and returns a specific variant:
/// - `ShieldedFeeExceedsBalance` when the fee exceeds spendable balance,
/// - `ShieldedAnchorMismatch` when witnesses are stale,
/// - `ShieldedTransitionBuildFailed` otherwise.
pub fn shielded_build_error(detail: String) -> TaskError {
    if let Some((amount, fee, spendable)) = parse_fee_exceeds_spendable(&detail) {
        TaskError::ShieldedFeeExceedsBalance {
            amount,
            fee,
            spendable,
        }
    // TODO: workaround — replace this upstream wording match with a typed
    // shielded anchor error when the SDK exposes one (see issue #714).
    } else if detail.contains("AnchorMismatch") {
        TaskError::ShieldedAnchorMismatch { detail }
    } else {
        TaskError::ShieldedTransitionBuildFailed { detail }
    }
}

/// Construct the appropriate `TaskError` for a shielded broadcast failure.
///
/// Checks for `InsufficientPoolNotesError` in the SDK error chain and returns
/// `ShieldedInsufficientPoolNotes` when matched, falling back to
/// `ShieldedBroadcastFailed` otherwise.
pub fn shielded_broadcast_error(e: SdkError) -> TaskError {
    let consensus_error = consensus_cause(&e);
    if let Some(ConsensusError::StateError(StateError::InsufficientPoolNotesError(pool_err))) =
        consensus_error
    {
        return TaskError::ShieldedInsufficientPoolNotes {
            current_count: pool_err.current_count(),
            minimum_required: pool_err.minimum_required(),
            source_error: Box::new(e),
        };
    }
    if let Some(ConsensusError::StateError(StateError::AddressNotEnoughFundsError(addr_err))) =
        consensus_error
    {
        return TaskError::ShieldedAddressInsufficientFunds {
            available: addr_err.balance(),
            required: addr_err.required_balance(),
            source_error: Box::new(e),
        };
    }
    if let Some(ConsensusError::StateError(StateError::AddressInvalidNonceError(_))) =
        consensus_error
    {
        return TaskError::ShieldedNonceMismatch {
            source_error: Box::new(e),
        };
    }
    TaskError::ShieldedBroadcastFailed {
        source: Box::new(e),
    }
}

/// Blanket conversion for lock poisoning errors. This is the recommended approach:
/// use `?` on `.read()`, `.write()`, or `.lock()` calls instead of explicit `map_err`.
/// The resource name is derived from `type_name::<T>()` automatically.
impl<T> From<std::sync::PoisonError<T>> for TaskError {
    fn from(_: std::sync::PoisonError<T>) -> Self {
        TaskError::LockPoisoned {
            resource: std::any::type_name::<T>(),
        }
    }
}

impl From<crate::model::wallet::passphrase::PassphraseError> for TaskError {
    fn from(e: crate::model::wallet::passphrase::PassphraseError) -> Self {
        use crate::model::wallet::passphrase::PassphraseError;
        match e {
            PassphraseError::TooShort { min } => TaskError::SingleKeyPassphraseTooShort { min },
            PassphraseError::TooLong { max } => TaskError::SingleKeyPassphraseTooLong { max },
            PassphraseError::Mismatch => TaskError::SingleKeyPassphraseMismatch,
        }
    }
}

impl From<crate::model::wallet::alias::AliasError> for TaskError {
    fn from(source: crate::model::wallet::alias::AliasError) -> Self {
        use crate::model::wallet::alias::AliasError;
        match source {
            AliasError::TooLong { .. } => TaskError::InvalidWalletAliasLength { source },
            AliasError::AlreadyUsed => TaskError::WalletAliasAlreadyUsed { source },
        }
    }
}

impl From<crate::model::wallet::PaymentValidationError> for TaskError {
    fn from(e: crate::model::wallet::PaymentValidationError) -> Self {
        use crate::model::wallet::PaymentValidationError;
        match e {
            PaymentValidationError::NoRecipients => TaskError::PaymentNoRecipients,
            PaymentValidationError::ZeroAmount => TaskError::PaymentZeroAmount,
        }
    }
}

impl From<crate::model::wallet::WalletCreationError> for TaskError {
    fn from(e: crate::model::wallet::WalletCreationError) -> Self {
        use crate::model::wallet::WalletCreationError;
        match e {
            WalletCreationError::PasswordTooShort { min } => {
                TaskError::WalletPasswordTooShort { min }
            }
            WalletCreationError::PasswordTooLong { max } => {
                TaskError::WalletPasswordTooLong { max }
            }
            WalletCreationError::Encryption { detail } => TaskError::EncryptionError { detail },
            WalletCreationError::KeyDerivation { source } => {
                TaskError::WalletKeyDerivationFailed { source }
            }
        }
    }
}

impl From<dashcore_rpc::Error> for TaskError {
    fn from(e: dashcore_rpc::Error) -> Self {
        if is_rpc_auth_error(&e) {
            return TaskError::CoreRpcAuthFailed;
        }
        if let dashcore_rpc::Error::JsonRpc(dashcore_rpc::jsonrpc::error::Error::Rpc(ref rpc_err)) =
            e
            && rpc_err.code == RPC_WALLET_NOT_SPECIFIED
        {
            return TaskError::CoreWalletNotConfigured;
        }
        TaskError::CoreRpc { source: e }
    }
}

impl TaskError {
    /// The error for a withdrawal from an identity of `identity_type` that no
    /// usable key can sign. A masternode or evonode may sign with its owner key
    /// as well as its payout key, so it gets
    /// [`TaskError::NoUsableNodeWithdrawalKey`], which names both; a user
    /// identity gets [`TaskError::NoUsableWithdrawalKey`].
    pub fn no_usable_withdrawal_key(identity_type: IdentityType) -> Self {
        match identity_type {
            IdentityType::User => TaskError::NoUsableWithdrawalKey,
            IdentityType::Masternode | IdentityType::Evonode => {
                TaskError::NoUsableNodeWithdrawalKey
            }
        }
    }

    /// The error for a token operation of `operation` that failed with `source`.
    ///
    /// The source is classified like any broadcast error, so a proof failure is
    /// logged and a rejection with a specific meaning (insufficient balance, a
    /// claim already taken, …) keeps its specific message. Both generic
    /// fallbacks keep the operation: an unclassified failure becomes
    /// [`TaskError::TokenOperationFailed`], an unclassified Platform refusal
    /// [`TaskError::TokenOperationRejected`].
    pub fn from_token_operation(operation: TokenOperationKind, source: SdkError) -> Self {
        match TaskError::from_broadcast_sdk_error(source, RequestType::BroadcastStateTransition) {
            TaskError::SdkError { source_error } => TaskError::TokenOperationFailed {
                operation,
                source_error,
            },
            TaskError::PlatformRejected { source_error } => TaskError::TokenOperationRejected {
                operation,
                source_error,
            },
            classified => classified,
        }
    }

    /// [`Self::from_token_operation`] for a failure the wallet runtime reported
    /// with its operation label (`PlatformWalletError::TokenOperationFailed`).
    pub fn from_token_operation_failure(operation: &'static str, source: SdkError) -> Self {
        Self::from_token_operation(TokenOperationKind::from_upstream_label(operation), source)
    }

    /// Classify an SDK error from a request to Platform, logging a failed
    /// Drive proof check (with its proof size and block) before reporting it
    /// as [`TaskError::ProofError`].
    pub(crate) fn from_broadcast_sdk_error(error: SdkError, request_type: RequestType) -> Self {
        match error {
            SdkError::DriveProofError(proof_error, proof_bytes, block_info) => {
                tracing::error!(
                    target: "proof_log",
                    request_type = ?request_type,
                    height = block_info.height,
                    time_ms = block_info.time_ms,
                    proof_bytes_len = proof_bytes.len(),
                    %proof_error,
                    "drive proof verification failed",
                );
                TaskError::ProofError {
                    source_error: Box::new(SdkError::DriveProofError(
                        proof_error,
                        proof_bytes,
                        block_info,
                    )),
                }
            }
            error => TaskError::from(error),
        }
    }
}

/// Why the DET identity signer could not resolve a signing key.
///
/// The upstream `Signer` trait can only return `ProtocolError`, which has no
/// variant carrying a typed source, so the signer starts its
/// `ProtocolError::Generic` text with [`Self::marker`] and `From<SdkError>`
/// maps the marker back to a dedicated `TaskError` variant. Intentional,
/// sanctioned exception to the no-string-parsing rule (see AGENTS.md): only
/// the fixed marker is matched; the text after it never reaches a banner.
// TODO(upstream): replace with a typed ProtocolError source variant in dashpay/platform
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SigningKeyUnavailableCause {
    /// The wallet the key derives from has no secret on this device.
    WalletSecretMissing,
    /// The wallet the key derives from is locked.
    WalletLocked,
    /// The user dismissed the password prompt.
    PasswordDeclined,
    /// A password is needed but no interactive prompt is available.
    PasswordUnavailable,
    /// The key's private half is missing from secure storage.
    KeyMissing,
    /// Any other resolution failure.
    Other,
}

impl SigningKeyUnavailableCause {
    const ALL: [Self; 6] = [
        Self::WalletSecretMissing,
        Self::WalletLocked,
        Self::PasswordDeclined,
        Self::PasswordUnavailable,
        Self::KeyMissing,
        Self::Other,
    ];

    /// The cause a key-resolution failure is reported as.
    pub fn of(error: &TaskError) -> Self {
        match error {
            TaskError::SecretSeamMissing => Self::WalletSecretMissing,
            TaskError::WalletLocked => Self::WalletLocked,
            TaskError::SecretPromptCancelled => Self::PasswordDeclined,
            TaskError::SecretPromptUnavailable => Self::PasswordUnavailable,
            TaskError::IdentityKeyMissing => Self::KeyMissing,
            _ => Self::Other,
        }
    }

    /// The fixed, DET-owned marker that starts the signer's error text.
    pub const fn marker(self) -> &'static str {
        match self {
            Self::WalletSecretMissing => "[det:signing-key-unavailable:wallet-secret-missing] ",
            Self::WalletLocked => "[det:signing-key-unavailable:wallet-locked] ",
            Self::PasswordDeclined => "[det:signing-key-unavailable:password-declined] ",
            Self::PasswordUnavailable => "[det:signing-key-unavailable:password-unavailable] ",
            Self::KeyMissing => "[det:signing-key-unavailable:key-missing] ",
            Self::Other => "[det:signing-key-unavailable:other] ",
        }
    }

    /// Prefix shared by every marker; a marker from a cause this build does
    /// not know still maps to [`Self::Other`].
    const MARKER_NAMESPACE: &'static str = "[det:signing-key-unavailable:";

    /// The cause whose marker starts an unwrapped signer error, if any.
    fn recognise(error: &SdkError) -> Option<Self> {
        let SdkError::Protocol(ProtocolError::Generic(text)) = error else {
            return None;
        };
        Self::ALL
            .into_iter()
            .find(|cause| text.starts_with(cause.marker()))
            .or_else(|| {
                text.starts_with(Self::MARKER_NAMESPACE)
                    .then_some(Self::Other)
            })
    }

    fn into_task_error(self, source_error: SdkError) -> TaskError {
        let source_error = Box::new(source_error);
        match self {
            Self::WalletSecretMissing => {
                TaskError::IdentitySigningWalletSecretMissing { source_error }
            }
            Self::WalletLocked => TaskError::IdentitySigningWalletLocked { source_error },
            Self::PasswordDeclined => TaskError::IdentitySigningPasswordDeclined { source_error },
            Self::PasswordUnavailable => {
                TaskError::IdentitySigningPasswordUnavailable { source_error }
            }
            Self::KeyMissing => TaskError::IdentitySigningKeyMissing { source_error },
            Self::Other => TaskError::IdentitySigningFailed { source_error },
        }
    }
}

impl From<SdkError> for TaskError {
    fn from(error: SdkError) -> Self {
        // DET's own signer failure, tagged by `QualifiedIdentity::sign`.
        // Intentional, sanctioned exception to the no-string-parsing rule (see AGENTS.md).
        // TODO(upstream): replace with a typed ProtocolError source variant in dashpay/platform
        if let Some(cause) = SigningKeyUnavailableCause::recognise(&error) {
            return cause.into_task_error(error);
        }

        if sdk_error_is_masternode_list_not_ready(&error) {
            return TaskError::MasternodeListNotReady {
                source_error: Box::new(error),
            };
        }

        // The broadcast went out and its result could not be read, so the
        // request may have completed. This comes first: every mapping below
        // that could match the cause, or the retry-exhaustion wrapper around
        // it, advises a retry, and a retried payment is built anew and can pay
        // twice.
        if error.is_state_transition_result_unconfirmed() {
            return TaskError::PlatformResultUnconfirmed {
                source_error: Box::new(error),
            };
        }

        // Check DapiClientError for domain errors carried as gRPC Internal status.
        // The SDK's From<DapiClientError> decodes `dash-serialized-consensus-error-bin`
        // metadata, but some platform errors arrive as plain Internal with descriptive
        // message text only. This is a message-based workaround; see issue #714 for the original fallback logic.
        // NOTE: a malicious node could spoof these messages; no auth/data impact.
        // TODO: replace with structured `dash-serialized-consensus-error-bin` decoding.
        if let SdkError::DapiClientError(DapiClientError::Transport(TransportError::Grpc(status))) =
            &error
            && status.code() == Code::Internal
        {
            let msg = status.message().to_lowercase();
            // Drive error: "a unique key with that hash already exists: {details}"
            // (IdentityError::UniqueKeyAlreadyExists in rs-drive/src/error/identity.rs)
            // TODO: workaround — replace with structured `drive-error-data-bin` decoding
            //       when the SDK exposes it (see issue #714).
            if msg.contains("a unique key with that hash already exists") {
                return TaskError::DuplicateIdentityPublicKey {
                    source_error: Box::new(error),
                };
            }
            // DPP consensus errors:
            //   "Duplicated public keys [..] found" (DuplicatedIdentityPublicKeyStateError)
            //   "Duplicated public keys [..] found" (DuplicatedIdentityPublicKeyBasicError)
            // Drive error:
            //   "identity key already exists for user error: {details}" (IdentityError::IdentityKeyAlreadyExists)
            // TODO: workaround — replace with structured decoding (see issue #714).
            if msg.contains("duplicated public key") || msg.contains("identity key already exists")
            {
                return TaskError::DuplicateIdentityPublicKey {
                    source_error: Box::new(error),
                };
            }
        }

        // Each consensus arm names its DPP pattern and the `TaskError` it maps to
        // in one place; the returned closure defers boxing the SDK error until
        // after the borrow-checked match on the consensus cause ends.
        type SdkErrorMapper = Box<dyn FnOnce(Box<SdkError>) -> TaskError>;

        let mapper: Option<SdkErrorMapper> =
            consensus_cause(&error).and_then(|ce| -> Option<SdkErrorMapper> {
                match ce {
                    ConsensusError::StateError(
                        StateError::DuplicatedIdentityPublicKeyStateError(_),
                    ) => Some(Box::new(|source_error| {
                        TaskError::DuplicateIdentityPublicKey { source_error }
                    })),
                    ConsensusError::StateError(
                        StateError::DuplicatedIdentityPublicKeyIdStateError(_),
                    ) => Some(Box::new(|source_error| {
                        TaskError::DuplicateIdentityPublicKeyId { source_error }
                    })),
                    ConsensusError::StateError(
                        StateError::IdentityPublicKeyAlreadyExistsForUniqueContractBoundsError(e),
                    ) => {
                        let contract_id = e.contract_id().to_string(Encoding::Base58);
                        Some(Box::new(move |source_error| {
                            TaskError::IdentityPublicKeyContractBoundsConflict {
                                contract_id,
                                source_error,
                            }
                        }))
                    }
                    ConsensusError::StateError(StateError::IdentityInsufficientBalanceError(e)) => {
                        let (available, required) = (e.balance(), e.required_balance());
                        Some(Box::new(move |source_error| {
                            TaskError::IdentityInsufficientBalance {
                                available,
                                required,
                                source_error,
                            }
                        }))
                    }
                    ConsensusError::StateError(StateError::MasternodeVotedTooManyTimesError(e)) => {
                        let (times_already_voted, max_times_allowed) =
                            (e.times_already_voted(), e.max_times_allowed());
                        Some(Box::new(move |source_error| {
                            TaskError::MasternodeVoteLimitReached {
                                times_already_voted,
                                max_times_allowed,
                                source_error,
                            }
                        }))
                    }
                    ConsensusError::BasicError(
                        BasicError::InvalidInstantAssetLockProofSignatureError(_),
                    ) => Some(Box::new(|source_error| {
                        TaskError::AssetLockInstantLockProofInvalid { source_error }
                    })),
                    ConsensusError::BasicError(
                        BasicError::IdentityAssetLockTransactionOutPointNotEnoughBalanceError(e),
                    ) => {
                        let (available, required) = (e.credits_left(), e.credits_required());
                        Some(Box::new(move |source_error| {
                            TaskError::AssetLockOutPointInsufficientBalance {
                                available,
                                required,
                                source_error,
                            }
                        }))
                    }
                    ConsensusError::BasicError(
                        BasicError::IdentityAssetLockTransactionOutPointAlreadyConsumedError(_),
                    ) => Some(Box::new(|source_error| {
                        TaskError::AssetLockOutPointAlreadyConsumed { source_error }
                    })),
                    ConsensusError::StateError(StateError::InsufficientPoolNotesError(e)) => {
                        let (current_count, minimum_required) =
                            (e.current_count(), e.minimum_required());
                        Some(Box::new(move |source_error| {
                            TaskError::ShieldedInsufficientPoolNotes {
                                current_count,
                                minimum_required,
                                source_error,
                            }
                        }))
                    }
                    ConsensusError::BasicError(BasicError::InvalidTokenNameCharacterError(e)) => {
                        let (form, token_name) = (e.form().to_string(), e.token_name().to_string());
                        Some(Box::new(move |source_error| {
                            TaskError::InvalidTokenNameCharacter {
                                form,
                                token_name,
                                source_error,
                            }
                        }))
                    }
                    ConsensusError::BasicError(BasicError::InvalidTokenNameLengthError(e)) => {
                        let (form, actual, min, max) =
                            (e.form().to_string(), e.actual(), e.min(), e.max());
                        Some(Box::new(move |source_error| {
                            TaskError::InvalidTokenNameLength {
                                form,
                                actual,
                                min,
                                max,
                                source_error,
                            }
                        }))
                    }
                    ConsensusError::BasicError(BasicError::InvalidTokenLanguageCodeError(e)) => {
                        let language_code = e.language_code().to_string();
                        Some(Box::new(move |source_error| {
                            TaskError::InvalidTokenLanguageCode {
                                language_code,
                                source_error,
                            }
                        }))
                    }
                    ConsensusError::BasicError(BasicError::DecimalsOverLimitError(e)) => {
                        let (decimals, max_decimals) = (e.decimals(), e.max_decimals());
                        Some(Box::new(move |source_error| {
                            TaskError::TokenDecimalsOverLimit {
                                decimals,
                                max_decimals,
                                source_error,
                            }
                        }))
                    }
                    ConsensusError::BasicError(BasicError::InvalidTokenBaseSupplyError(e)) => {
                        let base_supply = e.base_supply();
                        Some(Box::new(move |source_error| {
                            TaskError::InvalidTokenBaseSupply {
                                base_supply,
                                source_error,
                            }
                        }))
                    }
                    ConsensusError::StateError(StateError::RecipientIdentityDoesNotExistError(
                        e,
                    )) => {
                        let recipient_id = e.recipient_id().to_string(Encoding::Base58);
                        Some(Box::new(move |source_error| {
                            TaskError::TokenRecipientIdentityNotFound {
                                recipient_id,
                                source_error,
                            }
                        }))
                    }
                    ConsensusError::StateError(StateError::IdentityTokenAccountNotFrozenError(
                        e,
                    )) => {
                        let (identity_id, token_id, action) = (
                            e.identity_id().to_string(Encoding::Base58),
                            e.token_id().to_string(Encoding::Base58),
                            e.action().to_string(),
                        );
                        Some(Box::new(move |source_error| {
                            TaskError::TokenAccountNotFrozen {
                                identity_id,
                                token_id,
                                action,
                                source_error,
                            }
                        }))
                    }
                    ConsensusError::StateError(
                        StateError::TokenOncePerIdentityDistributionAlreadyClaimedError(e),
                    ) => {
                        let (token_id, identity_id, claimed_at_ms) =
                            (e.token_id(), e.identity_id(), e.claimed_at_ms());
                        Some(Box::new(move |source_error| {
                            TaskError::TokenOncePerIdentityAlreadyClaimed {
                                token_id,
                                identity_id,
                                claimed_at_ms,
                                source_error,
                            }
                        }))
                    }
                    ConsensusError::StateError(StateError::DuplicateUniqueIndexError(_)) => {
                        Some(Box::new(|source_error| TaskError::PlatformEntryConflict {
                            source_error,
                        }))
                    }
                    ConsensusError::StateError(
                        StateError::IdentityPublicKeyAlreadyExpiredError(e),
                    ) => {
                        let key_id = e.public_key_id();
                        Some(Box::new(move |source_error| TaskError::KeyExpiryInPast {
                            key_id,
                            source_error,
                        }))
                    }
                    ConsensusError::StateError(
                        StateError::IdentityPublicKeyLimitNotRaisedError(e),
                    ) => {
                        let key_id = e.public_key_id();
                        Some(Box::new(move |source_error| TaskError::KeyLimitNotRaised {
                            key_id,
                            source_error,
                        }))
                    }
                    ConsensusError::StateError(StateError::IdentityPublicKeyLimitNotSetError(
                        e,
                    )) => {
                        let key_id = e.public_key_id();
                        Some(Box::new(move |source_error| TaskError::KeyLimitNotSet {
                            key_id,
                            source_error,
                        }))
                    }
                    ConsensusError::SignatureError(
                        SignatureError::PublicKeyWithLimitsCannotUpdateKeyLimitsError(e),
                    ) => {
                        let key_id = e.public_key_id();
                        Some(Box::new(move |source_error| {
                            TaskError::KeyLimitsSignerHasLimits {
                                key_id,
                                source_error,
                            }
                        }))
                    }
                    ConsensusError::BasicError(
                        BasicError::IdentityPublicKeyLimitsNotAllowedError(e),
                    ) => {
                        let key_id = e.public_key_id();
                        Some(Box::new(move |source_error| TaskError::KeyLimitsRefused {
                            key_id,
                            source_error,
                        }))
                    }
                    ConsensusError::BasicError(
                        BasicError::InvalidIdentityPublicKeyBudgetError(e),
                    ) => {
                        let key_id = e.public_key_id();
                        Some(Box::new(move |source_error| TaskError::KeyLimitsRefused {
                            key_id,
                            source_error,
                        }))
                    }
                    ConsensusError::BasicError(BasicError::IdentityKeyLimitsUpdateEmptyError(
                        e,
                    )) => {
                        let key_id = e.public_key_id();
                        Some(Box::new(move |source_error| {
                            TaskError::KeyLimitsUpdateEmpty {
                                key_id,
                                source_error,
                            }
                        }))
                    }
                    ConsensusError::StateError(StateError::IdentityPublicKeyIsDisabledError(e)) => {
                        let key_id = e.public_key_index();
                        Some(Box::new(move |source_error| {
                            TaskError::IdentityKeyDisabled {
                                key_id,
                                source_error,
                            }
                        }))
                    }
                    ConsensusError::SignatureError(SignatureError::PublicKeyExpiredError(e)) => {
                        let (key_id, expired_at_ms) = (e.public_key_id(), e.expires_at());
                        Some(Box::new(move |source_error| TaskError::SigningKeyExpired {
                            key_id,
                            expired_at_ms,
                            source_error,
                        }))
                    }
                    ConsensusError::SignatureError(
                        SignatureError::PublicKeyBudgetExhaustedError(e),
                    ) => {
                        let key_id = e.public_key_id();
                        Some(Box::new(move |source_error| {
                            TaskError::SigningKeyBudgetExhausted {
                                key_id,
                                source_error,
                            }
                        }))
                    }
                    ConsensusError::StateError(
                        StateError::IdentityPublicKeyBudgetExceededError(e),
                    ) => {
                        let (key_id, remaining_budget, required_budget) =
                            (e.public_key_id(), e.remaining_budget(), e.required_budget());
                        Some(Box::new(move |source_error| {
                            TaskError::SigningKeyBudgetExceeded {
                                key_id,
                                remaining_budget,
                                required_budget,
                                source_error,
                            }
                        }))
                    }
                    ConsensusError::SignatureError(
                        SignatureError::ContractBoundedKeyOutOfBoundsError(e),
                    ) => {
                        let key_id = *e.public_key_id();
                        Some(Box::new(move |source_error| {
                            TaskError::SigningKeyOutOfContractBounds {
                                key_id,
                                source_error,
                            }
                        }))
                    }
                    ConsensusError::SignatureError(
                        SignatureError::ContractBoundedKeyNonBatchError(e),
                    ) => {
                        let key_id = *e.public_key_id();
                        Some(Box::new(move |source_error| {
                            TaskError::SigningKeyContractBoundForNonBatch {
                                key_id,
                                source_error,
                            }
                        }))
                    }
                    ConsensusError::StateError(
                        StateError::DocumentActionFeeAgreementNotSetError(_),
                    ) => Some(Box::new(|source_error| {
                        TaskError::DocumentActionFeeNotAgreed { source_error }
                    })),
                    ConsensusError::StateError(
                        StateError::DocumentActionFeeAgreementMismatchError(_),
                    ) => Some(Box::new(|source_error| {
                        TaskError::DocumentActionFeeChanged { source_error }
                    })),
                    ConsensusError::StateError(
                        StateError::DocumentActionFeeMultiplierNotToleratedError(e),
                    ) => {
                        let (known, current, tolerance) = (
                            e.known_fee_multiplier_permille(),
                            e.current_fee_multiplier_permille(),
                            e.increase_tolerance_percent(),
                        );
                        Some(Box::new(move |source_error| {
                            TaskError::DocumentActionFeeMultiplierRose {
                                known_fee_multiplier_permille: known,
                                current_fee_multiplier_permille: current,
                                increase_tolerance_percent: tolerance,
                                source_error,
                            }
                        }))
                    }
                    ConsensusError::StateError(StateError::ContractFeeClaimNotAllowedError(_)) => {
                        Some(Box::new(|source_error| {
                            TaskError::ContractFeeClaimNotAllowed { source_error }
                        }))
                    }
                    ConsensusError::StateError(
                        StateError::ContractFeesAlreadyClaimedThisEpochError(e),
                    ) => {
                        let epoch_index = e.epoch_index();
                        Some(Box::new(move |source_error| {
                            TaskError::ContractFeesAlreadyClaimedThisEpoch {
                                epoch_index,
                                source_error,
                            }
                        }))
                    }
                    ConsensusError::StateError(StateError::ContractFeesNothingToClaimError(_)) => {
                        Some(Box::new(|source_error| {
                            TaskError::ContractFeesNothingToClaim { source_error }
                        }))
                    }
                    ConsensusError::StateError(StateError::ContractUserBannedError(e)) => {
                        let (contract_id, identity_id) = (e.contract_id(), e.identity_id());
                        Some(Box::new(move |source_error| {
                            TaskError::ContractUserBanned {
                                contract_id,
                                identity_id,
                                source_error,
                            }
                        }))
                    }
                    ConsensusError::StateError(StateError::ContractUserSuspendedError(e)) => {
                        let (contract_id, identity_id, until_ms) =
                            (e.contract_id(), e.identity_id(), e.until());
                        Some(Box::new(move |source_error| {
                            TaskError::ContractUserSuspended {
                                contract_id,
                                identity_id,
                                until_ms,
                                source_error,
                            }
                        }))
                    }
                    ConsensusError::StateError(StateError::GasSponsorInsufficientBalanceError(
                        e,
                    )) => {
                        let (sponsor_id, balance, required_balance) =
                            (*e.sponsor_id(), e.balance(), e.required_balance());
                        Some(Box::new(move |source_error| {
                            TaskError::GasSponsorInsufficientBalance {
                                sponsor_id,
                                balance,
                                required_balance,
                                source_error,
                            }
                        }))
                    }
                    ConsensusError::StateError(StateError::GasFeesPaidByNotAllowedError(_)) => {
                        Some(Box::new(|source_error| {
                            TaskError::GasFeesPaidByNotAllowed { source_error }
                        }))
                    }
                    ConsensusError::StateError(
                        StateError::InconsistentGasFeesPaidByInBatchError(_),
                    ) => Some(Box::new(|source_error| {
                        TaskError::InconsistentGasFeesPayerInBatch { source_error }
                    })),
                    ConsensusError::StateError(
                        StateError::DocumentContestMaximumContendersReachedError(e),
                    ) => {
                        let max_contenders = e.max_contenders();
                        Some(Box::new(move |source_error| {
                            TaskError::DocumentContestContendersLimitReached {
                                max_contenders,
                                source_error,
                            }
                        }))
                    }
                    ConsensusError::StateError(StateError::TokenNotTransferableError(e)) => {
                        let token_id = *e.token_id();
                        Some(Box::new(move |source_error| {
                            TaskError::TokenNotTransferable {
                                token_id,
                                source_error,
                            }
                        }))
                    }
                    ConsensusError::StateError(
                        StateError::VoteChoiceNotAllowedForVotePollError(_),
                    ) => Some(Box::new(|source_error| TaskError::VoteChoiceNotAllowed {
                        source_error,
                    })),
                    ConsensusError::StateError(StateError::ReferencedDocumentPrecededError(e)) => {
                        let (document_id, preceding_document_id) =
                            (*e.document_id(), *e.preceding_document_id());
                        Some(Box::new(move |source_error| {
                            TaskError::ReferencedDocumentPreceded {
                                document_id,
                                preceding_document_id,
                                source_error,
                            }
                        }))
                    }
                    ConsensusError::BasicError(BasicError::NonTransferableTokenTradeableError(
                        e,
                    )) => {
                        let token_position = e.token_contract_position();
                        Some(Box::new(move |source_error| {
                            TaskError::NonTransferableTokenTradeable {
                                token_position,
                                source_error,
                            }
                        }))
                    }
                    ConsensusError::StateError(
                        StateError::DocumentImmutablePropertyChangedError(e),
                    ) => {
                        let document_id = e.document_id();
                        Some(Box::new(move |source_error| {
                            TaskError::DocumentImmutablePropertyChanged {
                                document_id,
                                source_error,
                            }
                        }))
                    }
                    ConsensusError::StateError(
                        StateError::ReferencedDocumentTypeNotDeletableError(e),
                    ) => {
                        let contract_id = *e.contract_id();
                        Some(Box::new(move |source_error| {
                            TaskError::ReferencedDocumentTypeNotDeletable {
                                contract_id,
                                source_error,
                            }
                        }))
                    }
                    ConsensusError::BasicError(
                        BasicError::DocumentActionFeesWithoutModerationError(_),
                    ) => Some(Box::new(|source_error| {
                        TaskError::DocumentActionFeesWithoutModeration { source_error }
                    })),
                    ConsensusError::BasicError(
                        BasicError::InvalidTokenOncePerIdentityDistributionAmountError(e),
                    ) => {
                        let (amount, max_amount) = (e.amount(), e.max_amount());
                        Some(Box::new(move |source_error| {
                            TaskError::InvalidOncePerIdentityDistributionAmount {
                                amount,
                                max_amount,
                                source_error,
                            }
                        }))
                    }
                    ConsensusError::BasicError(
                        BasicError::PreProgrammedDistributionAmountOverLimitError(e),
                    ) => {
                        let (token_position, timestamp_ms) = (e.token_position(), e.timestamp());
                        Some(Box::new(move |source_error| {
                            TaskError::PreProgrammedDistributionOverLimit {
                                token_position,
                                timestamp_ms,
                                source_error,
                            }
                        }))
                    }
                    _ => None,
                }
            });

        if let Some(mapper) = mapper {
            return mapper(Box::new(error));
        }

        let boxed = Box::new(error);
        // Extract timeout duration before consuming boxed.
        let timeout_secs = if let SdkError::TimeoutReached(d, _) = &*boxed {
            Some(d.as_secs())
        } else {
            None
        };

        match &*boxed {
            // gRPC transport errors
            SdkError::DapiClientError(DapiClientError::Transport(TransportError::Grpc(status))) => {
                match status.code() {
                    Code::Unavailable => match dapi_unavailable_cause(status) {
                        DapiUnavailableCause::InvalidCertificate => {
                            TaskError::DapiInvalidCertificate {
                                source_error: boxed,
                            }
                        }
                        DapiUnavailableCause::Timeout => TaskError::DapiTimeout {
                            source_error: boxed,
                        },
                        DapiUnavailableCause::Connection => TaskError::DapiConnectionRefused {
                            source_error: boxed,
                        },
                        DapiUnavailableCause::Unspecified => TaskError::DapiUnavailable {
                            source_error: boxed,
                        },
                    },
                    // Tonic reports a local response timeout as Cancelled with a typed source.
                    Code::Cancelled
                        if dapi_transport_sources(status)
                            .any(|source| source.is::<TimeoutExpired>()) =>
                    {
                        TaskError::DapiResponseTimeout {
                            source_error: boxed,
                        }
                    }
                    Code::Internal => TaskError::DapiInternalError {
                        source_error: boxed,
                    },
                    Code::DeadlineExceeded => TaskError::DapiDeadlineExceeded {
                        source_error: boxed,
                    },
                    Code::Unauthenticated | Code::PermissionDenied => TaskError::DapiAccessDenied {
                        source_error: boxed,
                    },
                    Code::ResourceExhausted => TaskError::DapiResourceExhausted {
                        source_error: boxed,
                    },
                    _ => TaskError::SdkError {
                        source_error: boxed,
                    },
                }
            }
            // DAPI client errors (non-gRPC)
            SdkError::DapiClientError(DapiClientError::NoAvailableAddresses) => {
                TaskError::DapiNoAddresses {
                    source_error: boxed,
                }
            }
            SdkError::DapiClientError(DapiClientError::NoAvailableAddressesToRetry(_)) => {
                TaskError::DapiAllAddressesExhausted {
                    source: std::sync::Arc::new(TaskError::SdkError {
                        source_error: boxed,
                    }),
                }
            }
            SdkError::DapiClientError(_) => TaskError::SdkError {
                source_error: boxed,
            },
            // SDK-level errors
            SdkError::StateTransitionBroadcastError(broadcast_error)
                if broadcast_error.cause.is_none() =>
            {
                TaskError::PlatformResultUnconfirmed {
                    source_error: boxed,
                }
            }
            SdkError::StateTransitionBroadcastError(_) => TaskError::PlatformRejected {
                source_error: boxed,
            },
            SdkError::TimeoutReached(..) => TaskError::SdkTimeout {
                timeout_secs: timeout_secs.unwrap_or(0),
                source_error: boxed,
            },
            SdkError::StaleNode(_) => TaskError::DapiStaleNode {
                source_error: boxed,
            },
            // The SDK could not learn the network's version for a reason that
            // can pass, so the feature may be active already: not an upgrade wait.
            SdkError::ProtocolVersionNotActive { .. }
                if boxed.is_transient_protocol_version_refusal() =>
            {
                TaskError::DapiUnavailable {
                    source_error: boxed,
                }
            }
            SdkError::ProtocolVersionNotActive { .. } => TaskError::PlatformFeatureNotActive {
                source_error: boxed,
            },
            SdkError::NoAvailableAddressesToRetry(_) => TaskError::DapiAllAddressesExhausted {
                source: std::sync::Arc::new(TaskError::SdkError {
                    source_error: boxed,
                }),
            },
            SdkError::Cancelled(_) => TaskError::OperationCancelled {
                source_error: boxed,
            },
            SdkError::AlreadyExists(_) => TaskError::PlatformAlreadyExists {
                source_error: boxed,
            },
            SdkError::InvalidRequest(_) => TaskError::PlatformRequestInvalid {
                source_error: boxed,
            },
            SdkError::NonceOverflow(_) => TaskError::IdentityNonceOverflow {
                source_error: boxed,
            },
            SdkError::IdentityNonceNotFound(_) => TaskError::IdentityNonceNotFound {
                source_error: boxed,
            },
            // Raised when a withdrawal/transfer is signed with (or falls back to)
            // a key whose private material the signer does not hold.
            SdkError::Protocol(ProtocolError::DesiredKeyWithTypePurposeSecurityLevelMissing(_)) => {
                TaskError::NoWithdrawalSigningKey {
                    source_error: boxed,
                }
            }
            // The SDK refuses these before signing; the same contract is
            // refused every time, so "try again later" would be wrong.
            SdkError::Protocol(ProtocolError::PrivateDocumentEntrySizeTooSmall {
                document_type_name,
                entry_size,
                minimum_entry_size,
            }) => TaskError::PrivateDocumentEntrySizeTooSmall {
                document_type: document_type_name.clone(),
                entry_size: *entry_size,
                minimum_entry_size: *minimum_entry_size,
                source_error: boxed,
            },
            SdkError::Protocol(ProtocolError::UnboundedPrivateDocumentProperty {
                document_type_name,
                property_name,
            }) => TaskError::PrivateDocumentPropertyUnbounded {
                document_type: document_type_name.clone(),
                property: property_name.clone(),
                source_error: boxed,
            },
            _ => TaskError::SdkError {
                source_error: boxed,
            },
        }
    }
}

/// Whether `error` is `SpvProvider::get_quorum_public_key` answering that the
/// masternode list has not synced yet (see `context_provider`).
///
/// The proof verifier wraps the provider's answer in `QuorumKeyUnavailable`,
/// and the SDK's conversion lifts a provider `Config` failure out of the proof
/// error to a top-level `ContextProviderError`, which it neither retries nor
/// bans a node for. That top-level error is what a request returns. The two
/// verifier shapes are matched as well, for an error that reaches DET without
/// passing through that conversion. Only the provider's own readiness text
/// counts: any other configuration failure is not a startup wait.
fn sdk_error_is_masternode_list_not_ready(error: &SdkError) -> bool {
    let provider_error = match error {
        SdkError::ContextProviderError(provider_error)
        | SdkError::Proof(
            dash_sdk::ProofVerifierError::QuorumKeyUnavailable {
                error: provider_error,
                ..
            }
            | dash_sdk::ProofVerifierError::ContextProviderError(provider_error),
        ) => provider_error,
        _ => return false,
    };
    matches!(
        provider_error,
        dash_sdk::error::ContextProviderError::Config(detail)
            if detail == crate::context_provider::MASTERNODE_LIST_NOT_READY_DETAIL
    )
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DapiUnavailableCause {
    InvalidCertificate,
    Timeout,
    Connection,
    Unspecified,
}

fn dapi_transport_sources(
    status: &Status,
) -> impl Iterator<Item = &(dyn std::error::Error + 'static)> {
    std::iter::successors(status.source(), |&source| {
        // An I/O error's source() can skip the error it contains.
        source
            .downcast_ref::<io::Error>()
            .and_then(io::Error::get_ref)
            .map(|inner| inner as &(dyn std::error::Error + 'static))
            .or_else(|| source.source())
    })
}

fn dapi_unavailable_cause(status: &Status) -> DapiUnavailableCause {
    let mut cause = DapiUnavailableCause::Unspecified;
    for source in dapi_transport_sources(status) {
        if matches!(
            source.downcast_ref::<rustls::Error>(),
            Some(rustls::Error::InvalidCertificate(_))
        ) {
            return DapiUnavailableCause::InvalidCertificate;
        }

        let io_kind = source.downcast_ref::<io::Error>().map(io::Error::kind);
        if io_kind == Some(io::ErrorKind::TimedOut) {
            cause = DapiUnavailableCause::Timeout;
        } else if cause == DapiUnavailableCause::Unspecified
            && (io_kind == Some(io::ErrorKind::ConnectionRefused) || source.is::<ConnectError>())
        {
            cause = DapiUnavailableCause::Connection;
        }
    }
    cause
}

fn sdk_error_is_dapi_reachability_failure(error: &SdkError) -> bool {
    match error {
        SdkError::DapiClientError(DapiClientError::Transport(TransportError::Grpc(status))) => {
            status.code() == Code::Unavailable
        }
        SdkError::DapiClientError(DapiClientError::NoAvailableAddresses)
        | SdkError::DapiClientError(DapiClientError::NoAvailableAddressesToRetry(_))
        | SdkError::NoAvailableAddressesToRetry(_) => true,
        _ => false,
    }
}

/// User-facing text for [`TaskError::WalletAlreadyImported`]: names the existing
/// wallet so the user knows which one to open.
fn wallet_already_imported_message(alias: Option<&str>) -> String {
    match alias {
        Some(alias) => format!(
            "This wallet has already been imported for this network as \"{alias}\". Open it from the Wallets screen, or enter a different recovery phrase."
        ),
        None => "This wallet has already been imported for this network. Open it from the Wallets screen, or enter a different recovery phrase.".to_owned(),
    }
}

fn wallet_identity_discovery_cancelled_message(stored: u32, unconfirmed_saves: bool) -> String {
    match (stored, unconfirmed_saves) {
        (0, false) => "Wallet identity search was cancelled. No identities were saved. Search again when you are ready.".to_owned(),
        (1, false) => "Wallet identity search was cancelled. One identity was saved. Search again when you are ready.".to_owned(),
        (count, false) => format!(
            "Wallet identity search was cancelled. {count} identities were saved. Search again when you are ready."
        ),
        (0, true) => "Wallet identity search was cancelled. A save could not be confirmed. Check your identities before searching again.".to_owned(),
        (1, true) => "Wallet identity search was cancelled. At least one identity was saved. Check your identities before searching again.".to_owned(),
        (count, true) => format!(
            "Wallet identity search was cancelled. At least {count} identities were saved. Check your identities before searching again."
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Each cause of a failed lineage check gets advice for that cause, and
    /// every advice ends by starting the app again.
    #[test]
    fn wallet_data_check_failure_advice_matches_its_cause() {
        let sqlite = |code| {
            WalletDataCheckError::Sqlite(rusqlite::Error::SqliteFailure(
                rusqlite::ffi::Error::new(code),
                None,
            ))
        };
        let cases = [
            (
                sqlite(rusqlite::ffi::SQLITE_BUSY),
                "Another program is using the file.",
            ),
            (
                sqlite(rusqlite::ffi::SQLITE_FULL),
                "Free up space on the disk",
            ),
            (
                sqlite(rusqlite::ffi::SQLITE_IOERR),
                "drive that contains the file is connected",
            ),
            (sqlite(rusqlite::ffi::SQLITE_NOMEM), "free up memory"),
            (
                sqlite(rusqlite::ffi::SQLITE_PERM),
                "permission to open this file",
            ),
            (
                sqlite(rusqlite::ffi::SQLITE_CANTOPEN),
                "permission to open this file",
            ),
            (
                WalletDataCheckError::Metadata {
                    path: "det-testnet.sqlite-wal".into(),
                    source: std::io::Error::from(std::io::ErrorKind::PermissionDenied),
                },
                "permission to open this file",
            ),
        ];
        for (source, advice) in cases {
            let message = TaskError::WalletDataCheckFailed {
                database: "det-testnet.sqlite".into(),
                source,
            }
            .to_string();
            assert!(message.contains(advice), "{advice}: {message}");
            assert!(message.ends_with("start Dash Evo Tool again."), "{message}");
        }
    }

    /// A data folder the app may not write to gets its own advice; any other
    /// file failure keeps the general one.
    #[test]
    fn data_folder_errors_name_permission_problems() {
        use crate::boot::PrepareEnvironmentError as Step;
        use std::io::{Error, ErrorKind};
        use std::path::PathBuf;
        let settings_file = |kind| Step::WriteSettingsFile {
            path: PathBuf::from("/data/.env"),
            source: Error::from(kind),
        };
        for kind in [ErrorKind::PermissionDenied, ErrorKind::ReadOnlyFilesystem] {
            assert!(matches!(
                TaskError::from_prepare_environment_error(settings_file(kind)),
                TaskError::DataFolderAccessDenied { .. }
            ));
        }
        let other = TaskError::from_prepare_environment_error(settings_file(ErrorKind::NotFound));
        assert!(
            matches!(other, TaskError::DataFolderSetupFailed { .. }),
            "{other:?}"
        );
        assert!(other.to_string().contains("/data/.env"), "{other}");
        assert!(!other.to_string().contains("disk space"), "{other}");
        assert!(
            format!("{other:?}").contains("WriteSettingsFile"),
            "{other:?}"
        );
    }

    /// A file above the data folder is not reported as a file at the
    /// folder's own path, which does not exist.
    #[test]
    fn data_folder_under_a_file_is_not_called_a_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join("file"), "").expect("write file");
        let path = dir.path().join("file").join("data");
        let source = crate::app_dir::ensure_data_dir_exists(&path)
            .expect_err("a file blocks the data folder's path");
        let error = TaskError::from_prepare_environment_error(
            crate::boot::PrepareEnvironmentError::CreateDataFolder { path, source },
        );
        assert!(
            matches!(error, TaskError::DataFolderSetupFailed { .. }),
            "{error:?}"
        );
    }

    /// Windows reports a file above the data folder as `AlreadyExists` from
    /// that ancestor. The data folder's own path is free, so it is not named
    /// as the file to move: the general setup advice keeps the cause. A file
    /// at the path itself is still named, whichever of the two kinds hit it.
    #[test]
    fn already_exists_names_the_data_folder_only_when_it_is_occupied() {
        use crate::boot::PrepareEnvironmentError as Step;
        use std::io::{Error, ErrorKind};
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("file");
        std::fs::write(&file, "").expect("write file");
        for kind in [ErrorKind::AlreadyExists, ErrorKind::InvalidInput] {
            let below_a_file = TaskError::from_prepare_environment_error(Step::CreateDataFolder {
                path: file.join("data"),
                source: Error::from(kind),
            });
            assert!(
                matches!(below_a_file, TaskError::DataFolderSetupFailed { .. }),
                "{kind:?}: {below_a_file:?}"
            );
            let at_a_file = TaskError::from_prepare_environment_error(Step::CreateDataFolder {
                path: file.clone(),
                source: Error::from(kind),
            });
            assert!(
                matches!(at_a_file, TaskError::DataFolderNotADirectory { .. }),
                "{kind:?}: {at_a_file:?}"
            );
        }
    }

    /// A vault the app may not open or write gets the data-folder permission
    /// advice; a held lock and a wrong passphrase keep their own handling.
    #[test]
    fn vault_access_failures_get_the_data_folder_advice() {
        use platform_wallet_storage::secrets::{IoError, SecretStoreError};
        use std::io::ErrorKind;
        let io = |kind| {
            SecretStoreError::Io(IoError {
                path: None,
                source: std::io::Error::from(kind),
            })
        };
        let class = |source| TaskError::SecretStore { source };
        for kind in [ErrorKind::PermissionDenied, ErrorKind::ReadOnlyFilesystem] {
            let error = vault_error(io(kind), class);
            assert!(
                matches!(error, TaskError::SecretStoreAccessDenied { .. }),
                "{error:?}"
            );
        }
        for source in [
            SecretStoreError::AlreadyLocked,
            SecretStoreError::WrongPassphrase,
            io(ErrorKind::WouldBlock),
        ] {
            let error = vault_error(source, class);
            assert!(matches!(error, TaskError::SecretStore { .. }), "{error:?}");
        }
    }

    /// Each data folder step and failure kind gets advice that can fix it:
    /// no home folder, a file in the folder's place, a full disk.
    #[test]
    fn data_folder_errors_give_step_specific_advice() {
        use crate::boot::PrepareEnvironmentError as Step;
        use std::io::{Error, ErrorKind};
        use std::path::PathBuf;

        let locate = TaskError::from_prepare_environment_error(Step::Locate {
            source: Error::from(ErrorKind::NotFound),
        });
        assert!(
            matches!(locate, TaskError::DataFolderNotFound { .. }),
            "{locate:?}"
        );
        assert!(locate.to_string().contains("home folder"), "{locate}");

        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("det");
        std::fs::write(&file, "").expect("write file");
        let occupied = TaskError::from_prepare_environment_error(Step::CreateDataFolder {
            path: file.clone(),
            source: Error::from(ErrorKind::InvalidInput),
        });
        assert!(
            matches!(occupied, TaskError::DataFolderNotADirectory { .. }),
            "{occupied:?}"
        );
        assert!(
            occupied.to_string().contains(&file.display().to_string()),
            "{occupied}"
        );
        assert!(
            occupied.to_string().contains("Move or rename"),
            "{occupied}"
        );

        let full = TaskError::from_prepare_environment_error(Step::WriteSettingsFile {
            path: PathBuf::from("/data/.env"),
            source: Error::from(ErrorKind::StorageFull),
        });
        assert!(
            matches!(full, TaskError::DataFolderDiskFull { .. }),
            "{full:?}"
        );
        assert!(full.to_string().contains("disk space"), "{full}");
    }

    /// A database the app may not open or write (read-only, no permission,
    /// access refused) gets the same advice as an unwritable data folder; any
    /// other database failure keeps the general one.
    #[test]
    fn database_open_errors_name_permission_problems() {
        use rusqlite::ffi;
        let sqlite = |code| rusqlite::Error::SqliteFailure(ffi::Error::new(code), None);
        let no_dir = std::path::Path::new("missing/data.db");
        let folder_message = TaskError::DataFolderAccessDenied {
            source: crate::boot::PrepareEnvironmentError::Locate {
                source: std::io::Error::from(std::io::ErrorKind::PermissionDenied),
            },
        }
        .to_string();
        for code in [
            ffi::SQLITE_READONLY,
            ffi::SQLITE_CANTOPEN,
            ffi::SQLITE_PERM,
            ffi::SQLITE_AUTH,
        ] {
            let error = TaskError::from_database_open_error(sqlite(code), no_dir);
            assert!(
                matches!(error, TaskError::DatabaseAccessDenied { .. }),
                "{code}: {error:?}"
            );
            assert_eq!(error.to_string(), folder_message);
        }
        for source in [sqlite(ffi::SQLITE_FULL), rusqlite::Error::InvalidQuery] {
            assert!(matches!(
                TaskError::from_database_open_error(source, no_dir),
                TaskError::Database { .. }
            ));
        }
    }

    /// A directory in the database file's place is not a permission problem,
    /// so it keeps the general database advice.
    #[test]
    fn database_path_that_is_a_directory_is_not_access_denied() {
        use rusqlite::ffi;
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir
            .path()
            .join(crate::database::legacy_backups::LEGACY_DATABASE);
        std::fs::create_dir(&db_path).expect("directory at the database path");
        let source = crate::database::Database::open_legacy_read_only(&db_path)
            .expect_err("a directory cannot be opened as a database");
        let error = TaskError::from_database_open_error(source, &db_path);
        assert!(matches!(error, TaskError::Database { .. }), "{error:?}");

        let is_dir =
            rusqlite::Error::SqliteFailure(ffi::Error::new(ffi::SQLITE_CANTOPEN_ISDIR), None);
        let error =
            TaskError::from_database_open_error(is_dir, std::path::Path::new("missing/data.db"));
        assert!(matches!(error, TaskError::Database { .. }), "{error:?}");

        let cant_open = rusqlite::Error::SqliteFailure(ffi::Error::new(ffi::SQLITE_CANTOPEN), None);
        let error = TaskError::from_database_open_error(cant_open, &db_path);
        assert!(matches!(error, TaskError::Database { .. }), "{error:?}");
    }
    use dash_sdk::dapi_client::DapiClientError;
    use dash_sdk::dapi_client::transport::TransportError;
    use dash_sdk::dpp::consensus::basic::data_contract::{
        DecimalsOverLimitError, InvalidTokenBaseSupplyError, InvalidTokenLanguageCodeError,
        InvalidTokenNameCharacterError, InvalidTokenNameLengthError,
    };
    use dash_sdk::dpp::consensus::basic::identity::InvalidInstantAssetLockProofSignatureError;
    use dash_sdk::dpp::consensus::state::identity::{
        IdentityInsufficientBalanceError,
        duplicated_identity_public_key_id_state_error::DuplicatedIdentityPublicKeyIdStateError,
        duplicated_identity_public_key_state_error::DuplicatedIdentityPublicKeyStateError,
        identity_public_key_already_exists_for_unique_contract_bounds_error::IdentityPublicKeyAlreadyExistsForUniqueContractBoundsError,
    };
    use dash_sdk::dpp::consensus::state::voting::masternode_voted_too_many_times::MasternodeVotedTooManyTimesError;
    use dash_sdk::dpp::identity::Purpose;
    use dash_sdk::platform::Identifier;

    const DAPI_EXHAUSTED_MESSAGE: &str = "All Dash network servers are unreachable. Wait a minute and retry. \
         If this keeps happening, open Settings and choose \"Refresh DAPI endpoints\" on Mainnet or Testnet. \
         For other networks, check your saved server addresses.";

    /// A joined task's panic message can embed any value. `TaskError`'s
    /// `Debug` reaches the banner's details panel and the log, so neither it
    /// nor anything in the error chain may repeat that message.
    #[test]
    fn join_error_never_repeats_the_panic_message() {
        const SYNTHETIC_SECRET: &str = "synthetic-secret-4be1d2";
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("runtime");
        let join_error = runtime
            .block_on(async {
                tokio::spawn(async {
                    let secret = std::hint::black_box(SYNTHETIC_SECRET.to_owned());
                    panic!("could not decrypt {secret}");
                })
                .await
            })
            .expect_err("the task panics");
        assert!(join_error.is_panic());

        let error = TaskError::from(join_error);
        let mut rendered = vec![format!("{error:?}"), error.to_string()];
        let mut source = std::error::Error::source(&error);
        while let Some(cause) = source {
            rendered.push(format!("{cause:?}"));
            rendered.push(cause.to_string());
            source = cause.source();
        }
        for text in &rendered {
            assert!(!text.contains(SYNTHETIC_SECRET), "leaked: {text}");
        }
        assert!(format!("{error:?}").contains("panicked: true"), "{error:?}");
    }

    /// The missing-wallet message offers both self-service paths: re-import
    /// from the recovery phrase on the same network, or the Settings restore.
    #[test]
    fn missing_wallet_secret_message_offers_both_recovery_paths() {
        let message = TaskError::SecretSeamMissing.to_string();
        assert!(message.contains("recovery phrase"), "{message}");
        assert!(message.contains("same network"), "{message}");
        assert!(
            message.contains("Restore from Previous Version in Settings"),
            "{message}"
        );
        assert!(!message.to_lowercase().contains("details"), "{message}");
        assert!(!message.to_lowercase().contains("support"), "{message}");
    }

    /// The pooled build's shortfall is the only balance check a Core send
    /// gets, so its message states both amounts in Dash, never in duffs.
    #[test]
    fn insufficient_funds_message_states_amounts_in_dash() {
        let message = TaskError::InsufficientFunds {
            available: 50_000_000,
            required: 100_000_000,
        }
        .to_string();
        assert!(message.contains("0.5 DASH"), "{message}");
        assert!(message.contains("1 DASH"), "{message}");
        assert!(!message.to_lowercase().contains("duff"), "{message}");
    }

    /// The asset-lock input-cap refusal is shared by identity registration,
    /// identity top-up, Platform-address funding, shielding and direct asset
    /// locks, so its text must fit every one of them: it names the counts and
    /// the fix, never a single operation.
    #[test]
    fn asset_lock_too_many_inputs_message_is_operation_neutral() {
        let message = TaskError::AssetLockTooManyInputs {
            count: 121,
            max: 100,
        }
        .to_string();
        assert!(message.contains("121"), "{message}");
        assert!(message.contains("100"), "{message}");
        assert!(message.contains("consolidate"), "{message}");
        for operation_word in ["transfer", "deposit", "platform", "identity", "shield"] {
            assert!(
                !message.to_lowercase().contains(operation_word),
                "must not name one operation ({operation_word}): {message}"
            );
        }
    }

    /// An unrelated generic protocol error stays the generic SDK variant.
    #[test]
    fn unrelated_generic_protocol_error_stays_an_sdk_error() {
        let error = TaskError::from(SdkError::Protocol(ProtocolError::Generic(
            "Key 3 not found in identity".into(),
        )));
        assert!(matches!(error, TaskError::SdkError { .. }), "{error:?}");
    }

    fn marked_signer_error(cause: SigningKeyUnavailableCause) -> SdkError {
        SdkError::Protocol(ProtocolError::Generic(format!(
            "{}SDK-carried text for identity Abc123",
            cause.marker()
        )))
    }

    /// Every signer cause maps to its own variant with a fixed banner that
    /// carries neither the marker nor any text that travelled through the SDK.
    #[test]
    fn each_signer_cause_maps_to_its_variant_with_a_fixed_banner() {
        use SigningKeyUnavailableCause as Cause;
        type IsVariant = fn(&TaskError) -> bool;
        let cases: [(Cause, TaskError, IsVariant); 6] = [
            (
                Cause::WalletSecretMissing,
                TaskError::SecretSeamMissing,
                |e| matches!(e, TaskError::IdentitySigningWalletSecretMissing { .. }),
            ),
            (Cause::WalletLocked, TaskError::WalletLocked, |e| {
                matches!(e, TaskError::IdentitySigningWalletLocked { .. })
            }),
            (
                Cause::PasswordDeclined,
                TaskError::SecretPromptCancelled,
                |e| matches!(e, TaskError::IdentitySigningPasswordDeclined { .. }),
            ),
            (
                Cause::PasswordUnavailable,
                TaskError::SecretPromptUnavailable,
                |e| matches!(e, TaskError::IdentitySigningPasswordUnavailable { .. }),
            ),
            (Cause::KeyMissing, TaskError::IdentityKeyMissing, |e| {
                matches!(e, TaskError::IdentitySigningKeyMissing { .. })
            }),
            (Cause::Other, TaskError::WalletKeyLookupFailed, |e| {
                matches!(e, TaskError::IdentitySigningFailed { .. })
            }),
        ];
        let mut banners = std::collections::BTreeSet::new();
        for (cause, resolution_error, is_expected) in cases {
            assert_eq!(Cause::of(&resolution_error), cause);
            assert!(cause.marker().starts_with(Cause::MARKER_NAMESPACE));
            let error = TaskError::from(marked_signer_error(cause));
            assert!(is_expected(&error), "{cause:?} -> {error:?}");
            let banner = error.to_string();
            assert!(!banner.contains("[det:"), "{banner}");
            assert!(!banner.contains("SDK-carried"), "{banner}");
            assert!(!banner.contains("Abc123"), "{banner}");
            assert!(banners.insert(banner), "each cause has its own message");
            assert!(
                format!("{error:?}").contains("SDK-carried text"),
                "the signer text stays in the details"
            );
        }
    }

    /// A marker from a cause this build does not know falls back to the
    /// generic signing variant, still with a fixed banner.
    #[test]
    fn unknown_signer_marker_falls_back_to_the_generic_variant() {
        let error = TaskError::from(SdkError::Protocol(ProtocolError::Generic(
            "[det:signing-key-unavailable:from-the-future] SDK-carried text".into(),
        )));
        assert!(
            matches!(error, TaskError::IdentitySigningFailed { .. }),
            "{error:?}"
        );
        assert!(!error.to_string().contains("SDK-carried"));
    }

    /// A marked signer error the SDK wrapped in another variant is not
    /// recognised (no string search) and never shows its text.
    #[test]
    fn rewrapped_signer_error_is_not_recognised_and_shows_no_sdk_text() {
        let text = format!(
            "{}SDK-carried text",
            SigningKeyUnavailableCause::WalletLocked.marker()
        );
        let error = TaskError::from(SdkError::Generic(text));
        assert!(
            !matches!(
                error,
                TaskError::IdentitySigningWalletLocked { .. }
                    | TaskError::IdentitySigningFailed { .. }
            ),
            "{error:?}"
        );
        let banner = error.to_string();
        assert!(!banner.contains("[det:"), "{banner}");
        assert!(!banner.contains("SDK-carried"), "{banner}");
    }

    fn dapi_connection_refused_error() -> TaskError {
        let status = dash_sdk::dapi_grpc::tonic::Status::unavailable("tcp connect error");
        let source_error = Box::new(SdkError::DapiClientError(DapiClientError::Transport(
            TransportError::Grpc(status),
        )));
        TaskError::DapiConnectionRefused { source_error }
    }

    fn wallet_sdk_connection_refused_error() -> platform_wallet::error::PlatformWalletError {
        let status = dash_sdk::dapi_grpc::tonic::Status::unavailable("tcp connect error");
        platform_wallet::error::PlatformWalletError::Sdk(SdkError::DapiClientError(
            DapiClientError::Transport(TransportError::Grpc(status)),
        ))
    }

    fn availability(configured_total: usize, live_count: usize) -> DapiAddressAvailability {
        DapiAddressAvailability {
            configured_total,
            live_count,
        }
    }

    fn dapi_sdk_source_ptr(error: &TaskError) -> *const SdkError {
        match error {
            TaskError::DapiConnectionRefused { source_error } => &**source_error,
            TaskError::DapiAllAddressesExhausted { source } => dapi_sdk_source_ptr(source),
            other => panic!("expected a DAPI reachability error, got {other:?}"),
        }
    }

    fn assert_duplicate_unique_index_broadcast_source(source_error: &SdkError) {
        assert!(matches!(
            source_error,
            SdkError::StateTransitionBroadcastError(broadcast_error)
                if broadcast_error.code == 40105
                    && matches!(
                        broadcast_error.cause.as_ref(),
                        Some(ConsensusError::StateError(
                            StateError::DuplicateUniqueIndexError(_)
                        ))
                    )
        ));
    }

    #[test]
    fn dapi_availability_context_exhausts_connection_refused_and_preserves_source() {
        let error = dapi_connection_refused_error();
        let original_source = dapi_sdk_source_ptr(&error);

        let contextualized = error.contextualize_dapi_availability(availability(1, 0));

        assert_eq!(contextualized.to_string(), DAPI_EXHAUSTED_MESSAGE);
        match contextualized {
            TaskError::DapiAllAddressesExhausted { source } => {
                assert!(std::ptr::eq(dapi_sdk_source_ptr(&source), original_source));
            }
            other => panic!("expected DapiAllAddressesExhausted, got {other:?}"),
        }
    }

    /// A request the SDK refuses as invalid, such as a document query no
    /// index covers, cannot succeed later: every node would answer it alike.
    /// Every task that passes SDK errors through `TaskError::from`, the
    /// document fetches among them, must say to change the request, not to
    /// try again later, and keep the SDK's refusal as the source. Matched on
    /// the typed variant, never on the SDK's text.
    #[test]
    fn an_invalid_request_says_to_change_it_and_keeps_the_sdk_refusal() {
        use std::error::Error;

        let error = TaskError::from(SdkError::InvalidRequest(
            "no index covers this query".to_string(),
        ));

        assert!(
            matches!(error, TaskError::PlatformRequestInvalid { .. }),
            "{error:?}"
        );
        assert_eq!(
            error.to_string(),
            "This request cannot be answered the way it was entered, and waiting will not change that. Change the request, for example the query or its filters, and try again."
        );
        assert!(
            matches!(
                error
                    .source()
                    .and_then(|source| source.downcast_ref::<Box<SdkError>>())
                    .map(Box::as_ref),
                Some(SdkError::InvalidRequest(_))
            ),
            "the SDK's refusal must stay in the source chain"
        );
    }

    /// The SDK refuses a contract whose private document type cannot hold its
    /// own documents. The same contract is refused every time, so the message
    /// names the type and what to change instead of advising a retry.
    #[test]
    fn private_document_refusals_name_the_type_and_the_fix() {
        let too_small = TaskError::from(SdkError::Protocol(
            ProtocolError::PrivateDocumentEntrySizeTooSmall {
                document_type_name: "request".to_string(),
                entry_size: 375,
                minimum_entry_size: 398,
            },
        ));
        assert!(
            matches!(
                &too_small,
                TaskError::PrivateDocumentEntrySizeTooSmall {
                    entry_size: 375,
                    minimum_entry_size: 398,
                    ..
                }
            ),
            "{too_small:?}"
        );
        assert_eq!(
            too_small.to_string(),
            "The private document type request stores entries of 375 bytes, but its largest document needs 398. For a new type, set its entry size to at least 398. For a type that is already registered, the entry size cannot change: make the added fields smaller, remove them, or define a new type."
        );

        let unbounded = TaskError::from(SdkError::Protocol(
            ProtocolError::UnboundedPrivateDocumentProperty {
                document_type_name: "request".to_string(),
                property_name: "label".to_string(),
            },
        ));
        assert_eq!(
            unbounded.to_string(),
            "The field label of the private document type request has no maximum size. Give it a maximum size and try again."
        );
    }

    /// What the SDK returns after a broadcast whose result could not be read
    /// because no server answered: the unconfirmed result itself, and the same
    /// wrapped by retry exhaustion.
    fn unconfirmed_result_errors() -> [SdkError; 2] {
        let unreachable = || {
            SdkError::DapiClientError(DapiClientError::Transport(TransportError::Grpc(
                dash_sdk::dapi_grpc::tonic::Status::unavailable("connection refused"),
            )))
        };
        [
            SdkError::StateTransitionResultUnconfirmed(Box::new(unreachable())),
            SdkError::NoAvailableAddressesToRetry(Box::new(
                SdkError::StateTransitionResultUnconfirmed(Box::new(unreachable())),
            )),
        ]
    }

    /// A request that was broadcast and whose result is unknown may have
    /// completed: a credit transfer retried on "try again" is built anew and
    /// pays twice. It must tell the user to check first, and keep its source.
    #[test]
    fn unconfirmed_result_says_to_check_before_retrying() {
        for sdk_error in unconfirmed_result_errors() {
            let error = TaskError::from(sdk_error);
            let TaskError::PlatformResultUnconfirmed { source_error } = &error else {
                panic!("expected PlatformResultUnconfirmed, got {error:?}");
            };
            assert!(source_error.is_state_transition_result_unconfirmed());
            assert_eq!(
                error.to_string(),
                "Your request was submitted, but its result could not be confirmed. Check whether it completed before trying again."
            );
        }
    }

    /// With every server unreachable the cause is a reachability failure, but
    /// the request may still have completed, so the availability message
    /// ("wait a minute and retry") must not replace the guidance. Nothing
    /// special-cases this today: the cause sits behind the unconfirmed result
    /// and is not seen as a reachability failure. This pins that outcome.
    #[test]
    fn dapi_availability_context_keeps_an_unconfirmed_result() {
        for sdk_error in unconfirmed_result_errors() {
            let direct =
                TaskError::from(sdk_error).contextualize_dapi_availability(availability(1, 0));
            assert!(
                matches!(direct, TaskError::PlatformResultUnconfirmed { .. }),
                "expected PlatformResultUnconfirmed, got {direct:?}"
            );

            let shared = std::sync::Arc::new(direct)
                .contextualize_shared_dapi_availability(availability(1, 0));
            assert!(
                matches!(*shared, TaskError::PlatformResultUnconfirmed { .. }),
                "expected PlatformResultUnconfirmed, got {shared:?}"
            );
        }
    }

    /// Each enrolment path names the credential the user is editing, while a
    /// vault read explains how to recover data written by an older build.
    #[test]
    fn too_long_refusals_are_specific_and_actionable() {
        use platform_wallet_storage::secrets::{MAX_PASSPHRASE_LEN, SecretStoreError};

        let vault = vault_error(
            SecretStoreError::PassphraseTooLong {
                found: MAX_PASSPHRASE_LEN + 1,
                max: MAX_PASSPHRASE_LEN,
            },
            |source| TaskError::SecretSeam { source },
        );

        assert_eq!(
            TaskError::WalletPasswordTooLong {
                max: MAX_PASSPHRASE_LEN,
            }
            .to_string(),
            "This wallet password is too long. Pick a shorter password and try again."
        );
        assert_eq!(
            TaskError::SingleKeyPassphraseTooLong {
                max: MAX_PASSPHRASE_LEN,
            }
            .to_string(),
            "This key passphrase is too long. Pick a shorter passphrase and try again."
        );
        assert_eq!(
            vault.to_string(),
            "This password is too long for this version of the app. If it already protects saved keys, reopen them with the previous version and change the password. Otherwise, choose a shorter password and try again."
        );
    }

    /// The pre-check variants carry no upstream error — nothing failed
    /// downstream — while the vault-level refusal keeps its chain. That
    /// difference is exactly why they are separate variants.
    #[test]
    fn pre_check_refusals_carry_no_source_unlike_the_vault_refusal() {
        use platform_wallet_storage::secrets::MAX_PASSPHRASE_LEN;
        use std::error::Error;

        assert!(
            TaskError::WalletPasswordTooLong {
                max: MAX_PASSPHRASE_LEN,
            }
            .source()
            .is_none()
        );
        assert!(
            TaskError::SingleKeyPassphraseTooLong {
                max: MAX_PASSPHRASE_LEN,
            }
            .source()
            .is_none()
        );
    }

    /// The model pre-checks convert into the pre-check variants, not into the
    /// vault-level one — so a caller matching on the layer still can.
    #[test]
    fn model_ceiling_errors_convert_to_the_pre_check_variants() {
        use platform_wallet_storage::secrets::MAX_PASSPHRASE_LEN;

        let from_wallet =
            TaskError::from(crate::model::wallet::WalletCreationError::PasswordTooLong {
                max: MAX_PASSPHRASE_LEN,
            });
        assert!(
            matches!(from_wallet, TaskError::WalletPasswordTooLong { max } if max == MAX_PASSPHRASE_LEN),
            "got {from_wallet:?}"
        );

        let from_passphrase =
            TaskError::from(crate::model::wallet::passphrase::PassphraseError::TooLong {
                max: MAX_PASSPHRASE_LEN,
            });
        assert!(
            matches!(from_passphrase, TaskError::SingleKeyPassphraseTooLong { max } if max == MAX_PASSPHRASE_LEN),
            "got {from_passphrase:?}"
        );
    }

    #[test]
    fn wallet_password_too_short_display_matches_model_guidance() {
        assert_eq!(
            TaskError::WalletPasswordTooShort { min: 8 }.to_string(),
            "Wallet passwords must be at least 8 UTF-8 bytes after trimming. Pick a longer one and try again."
        );
    }

    #[test]
    fn dapi_availability_context_keeps_connection_refused_when_an_address_is_live() {
        let contextualized =
            dapi_connection_refused_error().contextualize_dapi_availability(availability(1, 1));

        assert!(matches!(
            contextualized,
            TaskError::DapiConnectionRefused { .. }
        ));
    }

    #[test]
    fn dapi_availability_context_distinguishes_exhaustion_from_missing_configuration() {
        let exhausted = TaskError::from(SdkError::DapiClientError(
            DapiClientError::NoAvailableAddresses,
        ))
        .contextualize_dapi_availability(availability(1, 0));
        let unconfigured = TaskError::from(SdkError::DapiClientError(
            DapiClientError::NoAvailableAddresses,
        ))
        .contextualize_dapi_availability(availability(0, 0));

        assert!(matches!(
            exhausted,
            TaskError::DapiAllAddressesExhausted { .. }
        ));
        assert!(matches!(unconfigured, TaskError::DapiNoAddresses { .. }));
    }

    #[test]
    fn dapi_availability_context_leaves_unrelated_errors_unchanged() {
        let contextualized =
            TaskError::DocumentNotFound.contextualize_dapi_availability(availability(1, 0));

        assert!(matches!(contextualized, TaskError::DocumentNotFound));
    }

    #[test]
    fn dapi_availability_context_recurses_through_contact_request_envelope() {
        let request_id = Identifier::from([7; 32]);
        let source = dapi_connection_refused_error();
        let original_source = dapi_sdk_source_ptr(&source);
        let error = TaskError::DashPayContactRequestActionFailed {
            request_id,
            source: Box::new(source),
        };

        let contextualized = error.contextualize_dapi_availability(availability(1, 0));

        assert_eq!(contextualized.to_string(), DAPI_EXHAUSTED_MESSAGE);
        match contextualized {
            TaskError::DashPayContactRequestActionFailed {
                request_id: actual_request_id,
                source,
            } => {
                assert_eq!(actual_request_id, request_id);
                assert!(matches!(
                    source.as_ref(),
                    TaskError::DapiAllAddressesExhausted { .. }
                ));
                assert!(std::ptr::eq(dapi_sdk_source_ptr(&source), original_source));
            }
            other => panic!("expected contact-request context, got {other:?}"),
        }
    }

    #[test]
    fn dapi_availability_context_recurses_through_contact_info_envelope() {
        let identity_id = Identifier::from([6; 32]);
        let contact_id = Identifier::from([7; 32]);
        let source = dapi_connection_refused_error();
        let original_source = dapi_sdk_source_ptr(&source);
        let error = TaskError::DashPayContactInfoActionFailed {
            identity_id,
            contact_id,
            source: Box::new(source),
        };

        let contextualized = error.contextualize_dapi_availability(availability(1, 0));

        assert_eq!(contextualized.to_string(), DAPI_EXHAUSTED_MESSAGE);
        match contextualized {
            TaskError::DashPayContactInfoActionFailed {
                identity_id: actual_identity_id,
                contact_id: actual_contact_id,
                source,
            } => {
                assert_eq!(actual_identity_id, identity_id);
                assert_eq!(actual_contact_id, contact_id);
                assert!(matches!(
                    source.as_ref(),
                    TaskError::DapiAllAddressesExhausted { .. }
                ));
                assert!(std::ptr::eq(dapi_sdk_source_ptr(&source), original_source));
            }
            other => panic!("expected contact-info context, got {other:?}"),
        }
    }

    #[test]
    fn dapi_availability_context_detects_wallet_operation_sdk_failures() {
        let identity_id = Identifier::from([8; 32]);
        let errors = [
            TaskError::IdentityCreateRejected {
                source: Box::new(wallet_sdk_connection_refused_error()),
            },
            TaskError::IdentityTopUpRejected {
                identity_id,
                source: Box::new(wallet_sdk_connection_refused_error()),
            },
            TaskError::PlatformAddressFundRejected {
                source: Box::new(wallet_sdk_connection_refused_error()),
            },
        ];

        for (index, error) in errors.into_iter().enumerate() {
            let contextualized = error.contextualize_dapi_availability(availability(1, 0));
            assert_eq!(contextualized.to_string(), DAPI_EXHAUSTED_MESSAGE);
            let TaskError::DapiAllAddressesExhausted { source } = contextualized else {
                panic!("expected wallet SDK failure to be classified as endpoint exhaustion");
            };
            match index {
                0 => assert!(matches!(
                    source.as_ref(),
                    TaskError::IdentityCreateRejected { .. }
                )),
                1 => assert!(matches!(
                    source.as_ref(),
                    TaskError::IdentityTopUpRejected {
                        identity_id: actual,
                        ..
                    } if *actual == identity_id
                )),
                2 => assert!(matches!(
                    source.as_ref(),
                    TaskError::PlatformAddressFundRejected { .. }
                )),
                _ => unreachable!(),
            }
        }
    }

    #[test]
    fn dapi_availability_context_detects_reachability_through_any_task_error_source() {
        let error = TaskError::ScheduledVoteSweepFailed {
            network: Network::Testnet,
            source: Box::new(dapi_connection_refused_error()),
        };

        let contextualized = error.contextualize_dapi_availability(availability(1, 0));

        assert_eq!(contextualized.to_string(), DAPI_EXHAUSTED_MESSAGE);
        let TaskError::ScheduledVoteSweepAllAddressesExhausted { network, source } = contextualized
        else {
            panic!("expected exhausted scheduled-vote sweep context");
        };
        assert_eq!(network, Network::Testnet);
        assert!(matches!(
            source.as_ref(),
            TaskError::DapiConnectionRefused { .. }
        ));

        let shared_error = TaskError::ScheduledVoteRejected {
            source: std::sync::Arc::new(dapi_connection_refused_error()),
        };
        let contextualized = shared_error.contextualize_dapi_availability(availability(1, 0));
        assert!(matches!(
            contextualized,
            TaskError::ScheduledVoteAllAddressesExhausted { source }
                if matches!(source.as_ref(), TaskError::DapiConnectionRefused { .. })
        ));
    }

    #[test]
    fn dapi_context_keeps_non_dapi_scheduled_vote_messages() {
        let rejected = TaskError::ScheduledVoteRejected {
            source: std::sync::Arc::new(TaskError::DocumentNotFound),
        }
        .contextualize_dapi_availability(availability(1, 0));
        assert_eq!(
            rejected.to_string(),
            "The scheduled vote was not accepted. Wait a moment and try again."
        );

        let sweep = TaskError::ScheduledVoteSweepFailed {
            network: Network::Testnet,
            source: Box::new(TaskError::DocumentNotFound),
        }
        .contextualize_dapi_availability(availability(1, 0));
        assert_eq!(
            sweep.to_string(),
            "Scheduled votes could not be checked. Wait a moment and try again."
        );
    }

    #[test]
    fn a_request_action_failure_shows_the_underlying_reason_to_the_user() {
        let cause = TaskError::DocumentNotFound;
        let wrapped = TaskError::DashPayContactRequestActionFailed {
            request_id: Identifier::from([7; 32]),
            source: Box::new(TaskError::DocumentNotFound),
        };

        assert_eq!(
            wrapped.to_string(),
            cause.to_string(),
            "the request ID is for the screen; the user must still read why the action failed"
        );
    }

    #[test]
    fn an_incomplete_clear_reports_a_partial_wipe_and_preserves_the_first_failure() {
        let error = TaskError::WalletDataClearIncomplete {
            failed: 3,
            first_error: Box::new(TaskError::WalletBackendNotYetWired),
        };

        assert_eq!(
            error.to_string(),
            "Some of your saved wallet data could not be deleted. Restart the application, then try clearing your data again.",
            "the user must be told the wipe was incomplete and what to do, with no raw count or jargon"
        );

        let source = std::error::Error::source(&error).expect("a preserved first-failure source");
        assert_eq!(
            source.to_string(),
            TaskError::WalletBackendNotYetWired.to_string(),
            "the first underlying failure must remain reachable for diagnostics"
        );
    }

    #[test]
    fn a_contact_info_action_failure_shows_the_underlying_reason_to_the_user() {
        let cause = TaskError::DashPayContactInfoRead {
            source: ContactInfoReadError::DeserializeFailed,
        };
        let wrapped = TaskError::DashPayContactInfoActionFailed {
            identity_id: Identifier::from([6; 32]),
            contact_id: Identifier::from([7; 32]),
            source: Box::new(TaskError::DashPayContactInfoRead {
                source: ContactInfoReadError::DeserializeFailed,
            }),
        };

        assert_eq!(wrapped.to_string(), cause.to_string());
    }

    #[test]
    fn wrong_passphrase_classifier_matches_only_secret_store_wrong_passphrase() {
        use platform_wallet_storage::secrets::SecretStoreError;

        let wrong_pass = TaskError::SecretStore {
            source: Box::new(SecretStoreError::WrongPassphrase),
        };
        assert!(
            wrong_pass.is_secret_store_wrong_passphrase(),
            "SecretStore(WrongPassphrase) must route to the passphrase-prompt branch"
        );

        // Any other secret-store failure stays fatal — never prompts.
        let corrupt = TaskError::SecretStore {
            source: Box::new(SecretStoreError::Corruption),
        };
        assert!(
            !corrupt.is_secret_store_wrong_passphrase(),
            "SecretStore(Corruption) must remain fatal, not prompt"
        );

        // WrongPassphrase wrapped in a *different* variant must not match —
        // only the boot-path SecretStore open failure is recoverable.
        let seed_wrong_pass = TaskError::WalletSeedStorage {
            source: Box::new(SecretStoreError::WrongPassphrase),
        };
        assert!(
            !seed_wrong_pass.is_secret_store_wrong_passphrase(),
            "Only the SecretStore variant is the boot open seam"
        );

        // A wholly unrelated variant is fatal.
        assert!(!TaskError::ImportedKeyNotFound.is_secret_store_wrong_passphrase());
    }

    #[test]
    fn boot_passphrase_classifier_keeps_length_refusals_recoverable() {
        use platform_wallet_storage::secrets::{MAX_PASSPHRASE_LEN, SecretStoreError};

        let too_long = vault_error(
            SecretStoreError::PassphraseTooLong {
                found: MAX_PASSPHRASE_LEN + 1,
                max: MAX_PASSPHRASE_LEN,
            },
            |source| TaskError::SecretStore { source },
        );

        assert!(too_long.is_recoverable_secret_store_passphrase_error());
        assert!(
            TaskError::SecretStore {
                source: Box::new(SecretStoreError::WrongPassphrase),
            }
            .is_recoverable_secret_store_passphrase_error()
        );
        assert!(
            !TaskError::SecretStore {
                source: Box::new(SecretStoreError::Corruption),
            }
            .is_recoverable_secret_store_passphrase_error()
        );
    }

    /// The length refusal wins over every class variant, and carries the
    /// limit plus an action the user can actually take.
    ///
    /// Routing matters more than the wording: the class variants
    /// (`SecretSeam`, `WalletSeedStorage`, `IdentityKeyVault`, `SecretStore`)
    /// all tell the user to check disk space or restart, which for an
    /// over-long password is wrong and leaves the real fix undiscoverable.
    #[test]
    fn vault_error_routes_the_length_refusal_away_from_the_class_copy() {
        use platform_wallet_storage::secrets::{MAX_PASSPHRASE_LEN, SecretStoreError};

        let too_long = || SecretStoreError::PassphraseTooLong {
            found: MAX_PASSPHRASE_LEN + 1,
            max: MAX_PASSPHRASE_LEN,
        };

        // Every class the vault is reached through yields the same refusal:
        // the fix is identical regardless of which secret tripped it.
        for class in [
            (|source| TaskError::SecretSeam { source }) as fn(_) -> TaskError,
            |source| TaskError::WalletSeedStorage { source },
            |source| TaskError::SecretStore { source },
        ] {
            let mapped = vault_error(too_long(), class);
            assert!(
                matches!(mapped, TaskError::PassphraseTooLong { max, .. } if max == MAX_PASSPHRASE_LEN),
                "got {mapped:?}"
            );
            let msg = mapped.to_string();
            assert!(
                msg.contains("previous version") && msg.contains("shorter password"),
                "the recovery choices must be actionable: {msg}"
            );
            assert!(
                !msg.to_lowercase().contains("disk space"),
                "an over-long password is not a disk-space problem: {msg}"
            );
        }

        // Everything else still gets its class's own copy.
        let other = vault_error(SecretStoreError::Corruption, |source| {
            TaskError::SecretSeam { source }
        });
        assert!(
            matches!(other, TaskError::SecretSeam { .. }),
            "got {other:?}"
        );
    }

    /// The refusal preserves the upstream error chain, so `Debug`/logs keep
    /// the technical cause while `Display` stays user-facing.
    #[test]
    fn passphrase_too_long_preserves_its_source() {
        use platform_wallet_storage::secrets::{MAX_PASSPHRASE_LEN, SecretStoreError};
        use std::error::Error;

        let mapped = vault_error(
            SecretStoreError::PassphraseTooLong {
                found: MAX_PASSPHRASE_LEN + 1,
                max: MAX_PASSPHRASE_LEN,
            },
            |source| TaskError::SecretSeam { source },
        );
        let source = mapped.source().expect("the upstream cause is preserved");
        assert!(
            format!("{source:?}").contains("PassphraseTooLong"),
            "got {source:?}"
        );
    }

    #[test]
    fn secret_store_copy_drops_misleading_disk_space_claim() {
        use platform_wallet_storage::secrets::SecretStoreError;
        let msg = TaskError::SecretStore {
            source: Box::new(SecretStoreError::WrongPassphrase),
        }
        .to_string();
        assert!(
            !msg.to_lowercase().contains("disk space"),
            "secret-store open failure is not a disk-space problem: {msg}"
        );
    }

    #[test]
    fn rpc_http_401_converts_to_core_rpc_auth_failed() {
        let http_err = dashcore_rpc::jsonrpc::simple_http::Error::HttpErrorCode(401);
        let transport_err = dashcore_rpc::jsonrpc::error::Error::Transport(Box::new(http_err));
        let err: TaskError = dashcore_rpc::Error::JsonRpc(transport_err).into();
        assert!(
            matches!(err, TaskError::CoreRpcAuthFailed),
            "Expected CoreRpcAuthFailed, got: {err:?}"
        );
    }

    #[test]
    fn rpc_http_401_display_mentions_credentials() {
        let msg = TaskError::CoreRpcAuthFailed.to_string();
        assert!(msg.contains("credentials"));
        assert!(msg.contains("RPC password"));
    }

    #[test]
    fn is_rpc_auth_error_detects_401() {
        let http_err = dashcore_rpc::jsonrpc::simple_http::Error::HttpErrorCode(401);
        let transport_err = dashcore_rpc::jsonrpc::error::Error::Transport(Box::new(http_err));
        let rpc_err = dashcore_rpc::Error::JsonRpc(transport_err);
        assert!(is_rpc_auth_error(&rpc_err));
    }

    #[test]
    fn is_rpc_auth_error_ignores_other_http_codes() {
        let http_err = dashcore_rpc::jsonrpc::simple_http::Error::HttpErrorCode(403);
        let transport_err = dashcore_rpc::jsonrpc::error::Error::Transport(Box::new(http_err));
        let rpc_err = dashcore_rpc::Error::JsonRpc(transport_err);
        assert!(!is_rpc_auth_error(&rpc_err));
    }

    #[test]
    fn is_rpc_auth_error_ignores_rpc_errors() {
        let rpc_err = dashcore_rpc::jsonrpc::error::RpcError {
            code: -1,
            message: "Some error".to_string(),
            data: None,
        };
        let err = dashcore_rpc::Error::JsonRpc(dashcore_rpc::jsonrpc::error::Error::Rpc(rpc_err));
        assert!(!is_rpc_auth_error(&err));
    }

    #[test]
    fn display_message_is_user_friendly() {
        let msg = TaskError::CoreWalletNotConfigured.to_string();
        assert!(msg.contains("Wallets screen"));
        assert!(msg.contains("refresh"));
    }

    #[test]
    fn rpc_error_code_neg19_converts_to_core_wallet_not_configured() {
        let rpc_err = dashcore_rpc::jsonrpc::error::RpcError {
            code: -19,
            message: "Wallet file not specified".to_string(),
            data: None,
        };
        let err: TaskError =
            dashcore_rpc::Error::JsonRpc(dashcore_rpc::jsonrpc::error::Error::Rpc(rpc_err)).into();
        assert!(
            matches!(err, TaskError::CoreWalletNotConfigured),
            "Expected CoreWalletNotConfigured, got: {err:?}"
        );
    }

    #[test]
    fn other_rpc_error_converts_to_core_rpc() {
        let rpc_err = dashcore_rpc::jsonrpc::error::RpcError {
            code: -1,
            message: "Some other error".to_string(),
            data: None,
        };
        let err: TaskError =
            dashcore_rpc::Error::JsonRpc(dashcore_rpc::jsonrpc::error::Error::Rpc(rpc_err)).into();
        assert!(
            matches!(err, TaskError::CoreRpc { .. }),
            "Expected CoreRpc, got: {err:?}"
        );
    }

    #[test]
    fn from_sdk_error_duplicate_public_key() {
        let consensus =
            ConsensusError::from(DuplicatedIdentityPublicKeyStateError::new(vec![1, 2]));
        let sdk_err = SdkError::from(consensus);
        let err = TaskError::from(sdk_err);
        assert!(matches!(err, TaskError::DuplicateIdentityPublicKey { .. }));
    }

    #[test]
    fn from_sdk_error_duplicate_public_key_id() {
        let consensus = ConsensusError::from(DuplicatedIdentityPublicKeyIdStateError::new(vec![3]));
        let sdk_err = SdkError::from(consensus);
        let err = TaskError::from(sdk_err);
        assert!(matches!(
            err,
            TaskError::DuplicateIdentityPublicKeyId { .. }
        ));
    }

    #[test]
    fn from_sdk_error_duplicate_unique_index_dpns_named_fields_is_generic() {
        let err = TaskError::from(crate::test_support::duplicate_unique_index_broadcast_error(
            vec!["normalizedParentDomainName", "normalizedLabel"],
        ));

        assert_eq!(
            err.to_string(),
            "This request conflicts with an existing entry. Please use different values and try again."
        );
        match &err {
            TaskError::PlatformEntryConflict { source_error } => {
                assert_duplicate_unique_index_broadcast_source(source_error);
            }
            other => panic!("expected PlatformEntryConflict, got {other:?}"),
        }
    }

    #[test]
    fn from_sdk_error_duplicate_unique_index_other_document_is_actionable() {
        let err = TaskError::from(crate::test_support::duplicate_unique_index_broadcast_error(
            vec![
                "normalizedParentDomainName",
                "normalizedLabel",
                "serialNumber",
            ],
        ));

        assert_eq!(
            err.to_string(),
            "This request conflicts with an existing entry. Please use different values and try again."
        );
        match &err {
            TaskError::PlatformEntryConflict { source_error } => {
                assert_duplicate_unique_index_broadcast_source(source_error);
            }
            other => panic!("expected PlatformEntryConflict, got {other:?}"),
        }
    }

    #[test]
    fn from_sdk_error_duplicate_unique_index_boundary_property_counts_are_generic() {
        for properties in [vec![], vec!["normalizedLabel"]] {
            let err = TaskError::from(crate::test_support::duplicate_unique_index_broadcast_error(
                properties,
            ));

            match &err {
                TaskError::PlatformEntryConflict { source_error } => {
                    assert_duplicate_unique_index_broadcast_source(source_error);
                }
                other => panic!("expected PlatformEntryConflict, got {other:?}"),
            }
        }
    }

    fn protocol_version_not_active(cause: Option<Box<SdkError>>) -> SdkError {
        SdkError::ProtocolVersionNotActive {
            method: "get_contract_fee_pots",
            required: 15,
            feature: None,
            network: 14,
            pinned: false,
            cause,
        }
    }

    #[test]
    fn from_sdk_error_protocol_version_not_active_maps_to_platform_feature_not_active() {
        // The cause is this SDK's own setup: retrying cannot change the refusal.
        let permanent_cause = Box::new(SdkError::ContextProviderError(
            dash_sdk::error::ContextProviderError::Config("no quorum source".to_string()),
        ));
        for sdk_err in [
            protocol_version_not_active(None),
            protocol_version_not_active(Some(permanent_cause)),
        ] {
            let err = TaskError::from(sdk_err);
            match &err {
                TaskError::PlatformFeatureNotActive { source_error } => assert!(
                    matches!(**source_error, SdkError::ProtocolVersionNotActive { .. }),
                    "source not preserved: {source_error:?}"
                ),
                other => panic!("expected PlatformFeatureNotActive, got {other:?}"),
            }
        }
    }

    #[test]
    fn from_sdk_error_transient_protocol_version_refusal_maps_to_dapi_unavailable() {
        let sdk_err = protocol_version_not_active(Some(Box::new(SdkError::DapiClientError(
            DapiClientError::NoAvailableAddresses,
        ))));
        assert!(sdk_err.is_transient_protocol_version_refusal());
        match TaskError::from(sdk_err) {
            TaskError::DapiUnavailable { source_error } => assert!(
                matches!(*source_error, SdkError::ProtocolVersionNotActive { .. }),
                "source not preserved: {source_error:?}"
            ),
            other => panic!("expected DapiUnavailable, got {other:?}"),
        }
    }

    #[test]
    fn platform_feature_not_active_display_is_user_friendly() {
        let msg = TaskError::from(protocol_version_not_active(None)).to_string();
        assert!(msg.contains("Try again"), "no action in: {msg}");
        let lower = msg.to_lowercase();
        for jargon in ["protocol", "sdk", "version", "get_contract_fee_pots", "15"] {
            assert!(!lower.contains(jargon), "jargon {jargon:?} in: {msg}");
        }
    }

    #[test]
    fn from_sdk_error_missing_signing_key_maps_to_no_withdrawal_signing_key() {
        let sdk_err = SdkError::Protocol(
            ProtocolError::DesiredKeyWithTypePurposeSecurityLevelMissing(
                "specified withdrawal public key cannot be used for signing".to_string(),
            ),
        );
        let err = TaskError::from(sdk_err);
        assert!(
            matches!(err, TaskError::NoWithdrawalSigningKey { .. }),
            "Expected NoWithdrawalSigningKey, got: {err:?}"
        );
    }

    #[test]
    fn no_withdrawal_signing_key_display_is_user_friendly() {
        let sdk_err = SdkError::Protocol(
            ProtocolError::DesiredKeyWithTypePurposeSecurityLevelMissing(
                "specified withdrawal public key cannot be used for signing".to_string(),
            ),
        );
        let msg = TaskError::from(sdk_err).to_string();
        // Includes a concrete, self-serviceable next step.
        assert!(msg.contains("Key Info screen"), "no action in: {msg}");
        assert!(msg.contains("try again"), "no retry cue in: {msg}");
        // No jargon and no raw SDK/protocol text leaked into the user message.
        let lower = msg.to_lowercase();
        for jargon in [
            "consensus",
            "sdk",
            "nonce",
            "rpc",
            "protocol",
            "securitylevel",
        ] {
            assert!(
                !lower.contains(jargon),
                "jargon '{jargon}' leaked in: {msg}"
            );
        }
        assert!(
            !msg.contains("cannot be used for signing"),
            "raw SDK text leaked in: {msg}"
        );
    }

    #[test]
    fn from_sdk_error_contract_bounds_conflict() {
        let contract_id = Identifier::random();
        let identity_id = Identifier::random();
        let consensus = ConsensusError::from(
            IdentityPublicKeyAlreadyExistsForUniqueContractBoundsError::new(
                identity_id,
                contract_id,
                Purpose::AUTHENTICATION,
                2,
                1,
            ),
        );
        let sdk_err = SdkError::from(consensus);
        let err = TaskError::from(sdk_err);
        let expected_contract_id = contract_id.to_string(Encoding::Base58);
        assert!(
            matches!(err, TaskError::IdentityPublicKeyContractBoundsConflict { ref contract_id, .. } if *contract_id == expected_contract_id)
        );
    }

    #[test]
    fn from_sdk_error_broadcast_cause_duplicate_key() {
        let consensus = ConsensusError::from(DuplicatedIdentityPublicKeyStateError::new(vec![1]));
        let broadcast_err = dash_sdk::error::StateTransitionBroadcastError {
            code: 40206,
            message: "duplicate key".to_string(),
            cause: Some(consensus),
        };
        let sdk_err = SdkError::StateTransitionBroadcastError(broadcast_err);
        let err = TaskError::from(sdk_err);
        assert!(matches!(err, TaskError::DuplicateIdentityPublicKey { .. }));
    }

    #[test]
    fn from_sdk_error_generic_variant_falls_back_to_sdk_error() {
        let sdk_err = SdkError::Generic("connection timeout".to_string());
        let err = TaskError::from(sdk_err);
        assert!(
            matches!(err, TaskError::SdkError { .. }),
            "Expected SdkError, got: {err:?}"
        );
    }

    #[test]
    fn quorum_startup_error_maps_to_transient_task_error() {
        // Recheck this upstream-format contract on every dash-sdk bump.
        let sdk_detail = "masternode list not yet synced (quorums unavailable)";
        assert_eq!(
            crate::context_provider::MASTERNODE_LIST_NOT_READY_DETAIL,
            sdk_detail
        );
        // Through the SDK's own conversion of what the proof verifier returns
        // when the provider cannot give a quorum key, not a hand-built shape.
        let sdk_error = SdkError::from(dash_sdk::ProofVerifierError::QuorumKeyUnavailable {
            quorum_type: 6,
            quorum_hash: [0x51; 32],
            core_chain_locked_height: 1_000,
            error: dash_sdk::error::ContextProviderError::Config(sdk_detail.to_string()),
        });
        assert!(
            matches!(
                &sdk_error,
                SdkError::ContextProviderError(dash_sdk::error::ContextProviderError::Config(_))
            ),
            "the SDK lifts a provider configuration failure out of the proof error: {sdk_error:?}"
        );

        assert!(matches!(
            TaskError::from(sdk_error),
            TaskError::MasternodeListNotReady { .. }
        ));
    }

    /// Only the provider's readiness answer is a startup wait. Another
    /// configuration failure of the provider does not clear when sync catches
    /// up, so it must not show the readiness banner.
    #[test]
    fn another_provider_configuration_failure_is_not_a_startup_wait() {
        let sdk_error = SdkError::from(dash_sdk::ProofVerifierError::QuorumKeyUnavailable {
            quorum_type: 6,
            quorum_hash: [0x51; 32],
            core_chain_locked_height: 1_000,
            error: dash_sdk::error::ContextProviderError::Config("dump dir not set".to_string()),
        });

        assert!(!matches!(
            TaskError::from(sdk_error),
            TaskError::MasternodeListNotReady { .. }
        ));
    }

    #[test]
    fn from_sdk_error_broadcast_cause_none_message_duplicate_remains_unconfirmed() {
        let broadcast_err = dash_sdk::error::StateTransitionBroadcastError {
            code: 40206,
            message: "DuplicateIdentityPublicKeyStateError".to_string(),
            cause: None,
        };
        let sdk_err = SdkError::StateTransitionBroadcastError(broadcast_err);
        let err = TaskError::from(sdk_err);
        assert!(
            matches!(err, TaskError::PlatformResultUnconfirmed { .. }),
            "A message without a structured consensus cause must remain unconfirmed: {err:?}"
        );
        assert!(err.to_string().contains("could not be confirmed"));
    }

    #[test]
    fn from_sdk_error_broadcast_cause_none_unavailable_is_not_a_rejection() {
        let broadcast_err = dash_sdk::error::StateTransitionBroadcastError {
            code: Code::Unavailable as u32,
            message: "Tenderdash is not available".to_string(),
            cause: None,
        };
        let sdk_err = SdkError::StateTransitionBroadcastError(broadcast_err);
        let err = TaskError::from(sdk_err);

        assert!(
            matches!(err, TaskError::PlatformResultUnconfirmed { .. }),
            "A failed result wait after broadcast must not be presented as rejection: {err:?}"
        );
        let message = err.to_string();
        assert!(message.contains("submitted"));
        assert!(message.contains("could not be confirmed"));
        assert!(message.contains("before trying again"));
    }

    #[test]
    fn from_sdk_error_invalid_instant_lock_proof_via_consensus() {
        let consensus = ConsensusError::from(InvalidInstantAssetLockProofSignatureError::new());
        let sdk_err = SdkError::from(consensus);
        let err = TaskError::from(sdk_err);
        assert!(
            matches!(err, TaskError::AssetLockInstantLockProofInvalid { .. }),
            "Expected AssetLockInstantLockProofInvalid, got: {err:?}"
        );
    }

    #[test]
    fn from_sdk_error_invalid_instant_lock_proof_via_broadcast() {
        let consensus = ConsensusError::from(InvalidInstantAssetLockProofSignatureError::new());
        let broadcast_err = dash_sdk::error::StateTransitionBroadcastError {
            code: 40001,
            message: "instant lock proof invalid".to_string(),
            cause: Some(consensus),
        };
        let sdk_err = SdkError::StateTransitionBroadcastError(broadcast_err);
        let err = TaskError::from(sdk_err);
        assert!(
            matches!(err, TaskError::AssetLockInstantLockProofInvalid { .. }),
            "Expected AssetLockInstantLockProofInvalid, got: {err:?}"
        );
    }

    #[test]
    fn is_instant_lock_proof_invalid_detects_broadcast_error() {
        let consensus = ConsensusError::from(InvalidInstantAssetLockProofSignatureError::new());
        let broadcast_err = dash_sdk::error::StateTransitionBroadcastError {
            code: 40001,
            message: "instant lock proof invalid".to_string(),
            cause: Some(consensus),
        };
        let sdk_err = SdkError::StateTransitionBroadcastError(broadcast_err);
        assert!(is_instant_lock_proof_invalid(&sdk_err));
    }

    #[test]
    fn is_instant_lock_proof_invalid_rejects_unrelated_error() {
        let sdk_err = SdkError::Generic("connection timeout".to_string());
        assert!(!is_instant_lock_proof_invalid(&sdk_err));
    }

    #[test]
    fn dapi_tls_certificate_failure_points_to_endpoint_refresh() {
        use dash_sdk::dapi_grpc::tonic::{ConnectError, Status};
        use std::io::{Error, ErrorKind};

        for reason in [
            rustls::CertificateError::Expired,
            rustls::CertificateError::UnknownIssuer,
        ] {
            let tls_error = rustls::Error::InvalidCertificate(reason);
            let connect_error =
                ConnectError(Box::new(Error::new(ErrorKind::InvalidData, tls_error)));
            let status = Status::from_error(Box::new(connect_error));
            assert_eq!(status.code(), Code::Unavailable);

            let sdk_error =
                SdkError::from(DapiClientError::Transport(TransportError::Grpc(status)));
            let error = TaskError::from(sdk_error);
            assert!(error.contains_dapi_reachability_failure());
            let message = error.to_string();
            assert!(message.contains("secure connection"), "{message}");
            assert!(message.contains("Settings"), "{message}");
            assert!(message.contains("Refresh DAPI endpoints"), "{message}");
        }
    }

    #[test]
    fn dapi_unavailable_without_a_source_offers_retry_and_endpoint_refresh() {
        let status = dash_sdk::dapi_grpc::tonic::Status::unavailable(
            "connect error: connection timed out; invalid peer certificate",
        );
        let sdk_error = SdkError::from(DapiClientError::Transport(TransportError::Grpc(status)));
        let error = TaskError::from(sdk_error);
        assert!(
            matches!(error, TaskError::DapiUnavailable { .. }),
            "{error:?}"
        );
        let message = error.to_string();
        assert!(message.contains("Please retry"), "{message}");
        assert!(message.contains("Refresh DAPI endpoints"), "{message}");
    }

    #[test]
    fn dapi_grpc_unavailable_timeout_classifies_as_dapi_timeout() {
        let status = Status::from_error(Box::new(ConnectError(Box::new(io::Error::from(
            io::ErrorKind::TimedOut,
        )))));
        let dapi_err = DapiClientError::Transport(TransportError::Grpc(status));
        let sdk_err = SdkError::DapiClientError(dapi_err);
        let err = TaskError::from(sdk_err);
        assert!(
            matches!(err, TaskError::DapiTimeout { .. }),
            "Expected DapiTimeout, got: {err:?}"
        );
        let msg = err.to_string();
        assert!(
            msg.contains("timed out"),
            "Expected timeout message, got: {msg}"
        );
        assert!(
            msg.contains("Please retry"),
            "Expected retry hint, got: {msg}"
        );
    }

    #[test]
    fn dapi_grpc_response_timeout_offers_retry_guidance() {
        let status = Status::from_error(Box::new(TimeoutExpired(())));
        assert_eq!(status.code(), Code::Cancelled);
        let sdk_error = SdkError::from(DapiClientError::Transport(TransportError::Grpc(status)));
        let error = TaskError::from(sdk_error);
        let message = error.to_string();
        assert!(message.contains("took too long"), "{message}");
        assert!(message.contains("Please retry"), "{message}");
        assert!(!error.contains_dapi_reachability_failure());
        let Some(SdkError::DapiClientError(DapiClientError::Transport(TransportError::Grpc(
            status,
        )))) = error
            .source()
            .and_then(|source| source.downcast_ref::<Box<SdkError>>())
            .map(Box::as_ref)
        else {
            panic!("expected the original SDK transport error: {error:?}");
        };
        assert!(
            status
                .source()
                .is_some_and(|source| source.is::<TimeoutExpired>())
        );
    }

    #[test]
    fn dapi_grpc_cancellation_without_a_typed_timeout_keeps_the_fallback() {
        let status = Status::cancelled(TimeoutExpired(()).to_string());
        let sdk_error = SdkError::from(DapiClientError::Transport(TransportError::Grpc(status)));
        let error = TaskError::from(sdk_error);
        assert!(matches!(error, TaskError::SdkError { .. }), "{error:?}");
        assert!(!error.contains_dapi_reachability_failure());
    }

    #[test]
    fn dapi_grpc_internal_unique_key_classifies_as_duplicate() {
        let status = dash_sdk::dapi_grpc::tonic::Status::internal(
            "storage: identity: a unique key with that hash already exists",
        );
        let dapi_err = DapiClientError::Transport(TransportError::Grpc(status));
        let sdk_err = SdkError::DapiClientError(dapi_err);
        let err = TaskError::from(sdk_err);
        assert!(
            matches!(err, TaskError::DuplicateIdentityPublicKey { .. }),
            "Expected DuplicateIdentityPublicKey, got: {err:?}"
        );
    }

    #[test]
    fn dapi_grpc_internal_generic_classifies_as_dapi_internal_error() {
        let status = dash_sdk::dapi_grpc::tonic::Status::internal("something went wrong");
        let dapi_err = DapiClientError::Transport(TransportError::Grpc(status));
        let sdk_err = SdkError::DapiClientError(dapi_err);
        let err = TaskError::from(sdk_err);
        assert!(
            matches!(err, TaskError::DapiInternalError { .. }),
            "Expected DapiInternalError, got: {err:?}"
        );
        let msg = err.to_string();
        assert!(
            msg.contains("internal error"),
            "Expected internal error message, got: {msg}"
        );
    }

    #[test]
    fn dapi_grpc_deadline_exceeded_classifies_as_dapi_deadline_exceeded() {
        let status = dash_sdk::dapi_grpc::tonic::Status::deadline_exceeded("timeout");
        let dapi_err = DapiClientError::Transport(TransportError::Grpc(status));
        let sdk_err = SdkError::DapiClientError(dapi_err);
        let err = TaskError::from(sdk_err);
        assert!(
            matches!(err, TaskError::DapiDeadlineExceeded { .. }),
            "Expected DapiDeadlineExceeded, got: {err:?}"
        );
        let msg = err.to_string();
        assert!(
            msg.contains("took too long"),
            "Expected deadline message, got: {msg}"
        );
    }

    #[test]
    fn dapi_no_available_addresses_classifies_as_dapi_no_addresses() {
        let dapi_err = DapiClientError::NoAvailableAddresses;
        let sdk_err = SdkError::DapiClientError(dapi_err);
        let err = TaskError::from(sdk_err);
        assert!(
            matches!(err, TaskError::DapiNoAddresses { .. }),
            "Expected DapiNoAddresses, got: {err:?}"
        );
        let msg = err.to_string();
        assert!(
            msg.contains("configured") || msg.contains("settings"),
            "Expected config message, got: {msg}"
        );
    }

    #[test]
    fn display_message_for_instant_lock_proof_invalid() {
        let consensus = ConsensusError::from(InvalidInstantAssetLockProofSignatureError::new());
        let sdk_err = SdkError::from(consensus);
        let err = TaskError::from(sdk_err);
        let msg = err.to_string();
        assert!(msg.contains("could not be verified instantly"));
        assert!(msg.contains("included in a block"));
    }

    #[test]
    fn is_rpc_connection_error_detects_socket_error() {
        let socket_err = dashcore_rpc::jsonrpc::simple_http::Error::SocketError(
            std::io::Error::new(std::io::ErrorKind::ConnectionRefused, "Connection refused"),
        );
        let transport_err = dashcore_rpc::jsonrpc::error::Error::Transport(Box::new(socket_err));
        let rpc_err = dashcore_rpc::Error::JsonRpc(transport_err);
        assert!(is_rpc_connection_error(&rpc_err));
    }

    #[test]
    fn is_rpc_connection_error_ignores_http_error_codes() {
        let http_err = dashcore_rpc::jsonrpc::simple_http::Error::HttpErrorCode(500);
        let transport_err = dashcore_rpc::jsonrpc::error::Error::Transport(Box::new(http_err));
        let rpc_err = dashcore_rpc::Error::JsonRpc(transport_err);
        assert!(!is_rpc_connection_error(&rpc_err));
    }

    #[test]
    fn is_rpc_connection_error_ignores_rpc_errors() {
        let rpc_err = dashcore_rpc::jsonrpc::error::RpcError {
            code: -1,
            message: "Some error".to_string(),
            data: None,
        };
        let err = dashcore_rpc::Error::JsonRpc(dashcore_rpc::jsonrpc::error::Error::Rpc(rpc_err));
        assert!(!is_rpc_connection_error(&err));
    }

    #[test]
    fn from_sdk_error_insufficient_balance_via_consensus() {
        let identity_id = Identifier::random();
        let consensus = ConsensusError::from(IdentityInsufficientBalanceError::new(
            identity_id,
            12_656_420,
            42_332_820,
        ));
        let sdk_err = SdkError::from(consensus);
        let err = TaskError::from(sdk_err);
        assert!(
            matches!(
                err,
                TaskError::IdentityInsufficientBalance {
                    available: 12_656_420,
                    required: 42_332_820,
                    ..
                }
            ),
            "Expected IdentityInsufficientBalance, got: {err:?}"
        );
    }

    #[test]
    fn from_sdk_error_insufficient_balance_via_broadcast() {
        let identity_id = Identifier::random();
        let consensus =
            ConsensusError::from(IdentityInsufficientBalanceError::new(identity_id, 100, 500));
        let broadcast_err = dash_sdk::error::StateTransitionBroadcastError {
            code: 40200,
            message: "insufficient balance".to_string(),
            cause: Some(consensus),
        };
        let sdk_err = SdkError::StateTransitionBroadcastError(broadcast_err);
        let err = TaskError::from(sdk_err);
        assert!(
            matches!(
                err,
                TaskError::IdentityInsufficientBalance {
                    available: 100,
                    required: 500,
                    ..
                }
            ),
            "Expected IdentityInsufficientBalance, got: {err:?}"
        );
    }

    #[test]
    fn insufficient_balance_display_includes_amounts_and_action() {
        let identity_id = Identifier::random();
        let consensus = ConsensusError::from(IdentityInsufficientBalanceError::new(
            identity_id,
            12_656_420,
            42_332_820,
        ));
        let sdk_err = SdkError::from(consensus);
        let err = TaskError::from(sdk_err);
        let msg = err.to_string();
        assert!(
            msg.contains("DASH"),
            "Expected DASH amounts in message, got: {msg}"
        );
        assert!(
            msg.contains("top up"),
            "Expected actionable guidance in message, got: {msg}"
        );
    }

    #[test]
    fn from_sdk_error_vote_limit_via_consensus_is_specific() {
        let consensus = ConsensusError::from(MasternodeVotedTooManyTimesError::new(
            Identifier::random(),
            6,
            5,
        ));
        let err = TaskError::from(SdkError::from(consensus));

        assert!(
            matches!(
                &err,
                TaskError::MasternodeVoteLimitReached {
                    times_already_voted: 6,
                    max_times_allowed: 5,
                    ..
                }
            ),
            "Expected MasternodeVoteLimitReached, got: {err:?}"
        );
        assert_eq!(
            err.to_string(),
            "This node has already cast the maximum 5 votes allowed for this contest and can't vote again. Choose another contest to vote on."
        );
    }

    #[test]
    fn from_sdk_error_vote_limit_via_broadcast_is_specific() {
        let consensus = ConsensusError::from(MasternodeVotedTooManyTimesError::new(
            Identifier::random(),
            6,
            5,
        ));
        let broadcast_err = dash_sdk::error::StateTransitionBroadcastError {
            code: 40303,
            message: "vote limit reached".to_string(),
            cause: Some(consensus),
        };
        let err = TaskError::from(SdkError::StateTransitionBroadcastError(broadcast_err));

        assert!(
            matches!(
                &err,
                TaskError::MasternodeVoteLimitReached {
                    times_already_voted: 6,
                    max_times_allowed: 5,
                    ..
                }
            ),
            "Expected MasternodeVoteLimitReached, got: {err:?}"
        );
        assert_eq!(
            err.to_string(),
            "This node has already cast the maximum 5 votes allowed for this contest and can't vote again. Choose another contest to vote on."
        );
    }

    #[test]
    fn connection_failed_display_includes_url() {
        let socket_err = dashcore_rpc::jsonrpc::simple_http::Error::SocketError(
            std::io::Error::new(std::io::ErrorKind::ConnectionRefused, "Connection refused"),
        );
        let err = TaskError::CoreRpcConnectionFailed {
            url: "127.0.0.1:9998".to_string(),
            source: Some(Box::new(dashcore_rpc::Error::JsonRpc(
                dashcore_rpc::jsonrpc::error::Error::Transport(Box::new(socket_err)),
            ))),
        };
        let msg = err.to_string();
        assert!(
            msg.contains("127.0.0.1:9998"),
            "Expected URL in message, got: {msg}"
        );
        assert!(msg.contains("Dash Core"));
        assert!(msg.contains("network settings"));
    }

    #[test]
    fn parse_fee_exceeds_spendable_unshield() {
        let detail = "Shielded transaction build error: unshield amount 188000000000 + fee 180841600 = 188180841600 exceeds total spendable value 188000000000";
        let result = parse_fee_exceeds_spendable(detail);
        assert_eq!(
            result,
            Some((188_000_000_000, 180_841_600, 188_000_000_000))
        );
    }

    #[test]
    fn parse_fee_exceeds_spendable_transfer() {
        let detail = "transfer amount 500000000000 + fee 200000000 = 500200000000 exceeds total spendable value 400000000000";
        let result = parse_fee_exceeds_spendable(detail);
        assert_eq!(
            result,
            Some((500_000_000_000, 200_000_000, 400_000_000_000))
        );
    }

    #[test]
    fn parse_fee_exceeds_spendable_no_match() {
        let detail = "some other error message";
        assert_eq!(parse_fee_exceeds_spendable(detail), None);
    }

    #[test]
    fn shielded_build_error_produces_fee_variant_on_match() {
        let detail = "unshield amount 188000000000 + fee 180841600 = 188180841600 exceeds total spendable value 188000000000".to_string();
        let err = shielded_build_error(detail);
        assert!(
            matches!(
                err,
                TaskError::ShieldedFeeExceedsBalance {
                    amount: 188_000_000_000,
                    fee: 180_841_600,
                    spendable: 188_000_000_000,
                }
            ),
            "Expected ShieldedFeeExceedsBalance, got: {err:?}"
        );
    }

    #[test]
    fn shielded_build_error_falls_back_on_no_match() {
        let detail = "some other build error".to_string();
        let err = shielded_build_error(detail);
        assert!(
            matches!(err, TaskError::ShieldedTransitionBuildFailed { .. }),
            "Expected ShieldedTransitionBuildFailed, got: {err:?}"
        );
    }

    /// The shielded recovery messages interpolate only DET-owned fields and
    /// never echo the upstream `reason` (which targets developers).
    #[test]
    fn shielded_recovery_displays_are_actionable_and_hide_upstream_reason() {
        use platform_wallet::error::PlatformWalletError as P;
        const REASON: &str = "pending spend row 7 has an ill-formed nullifier";

        let corrupted = |account_index| TaskError::ShieldedRecoveryCorrupted {
            account_index,
            source: Box::new(P::ShieldedRecoveryCorrupted {
                account_index,
                reason: REASON.to_string(),
            }),
        };
        let with_account = corrupted(Some(3)).to_string();
        assert!(with_account.contains("#3"), "got: {with_account}");
        let without_account = corrupted(None).to_string();
        assert!(!without_account.contains('#'), "got: {without_account}");

        let keys = TaskError::ShieldedRecoveryKeysRequired {
            account_index: 2,
            source: Box::new(P::ShieldedRecoveryKeysRequired {
                account_index: 2,
                reason: REASON.to_string(),
            }),
        }
        .to_string();
        assert!(keys.contains("#2"), "got: {keys}");

        let identity_id = Identifier::from([0x5D; 32]);
        let pending = TaskError::ShieldedIdentityDebitPending {
            identity_id,
            source: Box::new(P::ShieldedIdentityDebitPending {
                identity_id: [0x5D; 32],
            }),
        }
        .to_string();
        assert!(
            pending.contains(&identity_id.to_string(Encoding::Base58)),
            "got: {pending}"
        );

        for msg in [&with_account, &without_account, &keys, &pending] {
            assert!(!msg.contains(REASON), "upstream reason leaked: {msg}");
        }
        // Each action names a flow DET actually has (Remove + import with the
        // recovery phrase; unlock/restore; wait) — never an absent backup flow.
        for msg in [&with_account, &without_account] {
            assert!(
                msg.contains("recovery phrase") && msg.contains("import it again"),
                "no remove-and-import action in: {msg}"
            );
            assert!(!msg.contains("backup"), "no backup flow exists: {msg}");
        }
        for msg in [&keys, &pending] {
            assert!(msg.contains("then try again"), "no action in: {msg}");
        }
    }

    #[test]
    fn shielded_insufficient_balance_display_shows_dash() {
        let err = TaskError::ShieldedInsufficientBalance {
            available: 100_000_000_000,
            required: 250_000_000_000,
            source: Box::new(
                platform_wallet::error::PlatformWalletError::ShieldedInsufficientBalance {
                    available: 100_000_000_000,
                    required: 250_000_000_000,
                },
            ),
        };
        assert_eq!(
            err.to_string(),
            "Insufficient shielded balance: you have 1 DASH but need 2.5 DASH. Please shield more credits."
        );
    }

    #[test]
    fn shielded_withdrawal_below_minimum_display_shows_dash() {
        let err = TaskError::ShieldedWithdrawalBelowMinimum {
            source: crate::model::validation::ShieldedWithdrawalAmountError {
                minimum: 180_841_600,
            },
        };
        assert_eq!(
            err.to_string(),
            "The withdrawal amount is too small. Enter at least 0.001808416 DASH."
        );
    }

    #[test]
    fn shielded_fee_exceeds_balance_display_shows_dash() {
        let err = TaskError::ShieldedFeeExceedsBalance {
            amount: 188_000_000_000,
            fee: 180_841_600,
            spendable: 188_000_000_000,
        };
        let msg = err.to_string();
        assert!(
            msg.contains("0.0018"),
            "Expected fee in Dash in message, got: {msg}"
        );
        assert!(
            msg.contains("Reduce the amount"),
            "Expected actionable guidance, got: {msg}"
        );
    }

    #[test]
    fn format_credits_as_dash_basic() {
        assert_eq!(format_credits_as_dash(100_000_000_000), "1 DASH");
        assert_eq!(format_credits_as_dash(180_841_600), "0.001808416 DASH");
        assert_eq!(format_credits_as_dash(0), "0 DASH");
        assert_eq!(format_credits_as_dash(250_000_000_000), "2.5 DASH");
    }

    #[test]
    fn from_sdk_error_insufficient_pool_notes_via_consensus() {
        use dash_sdk::dpp::consensus::state::shielded::insufficient_pool_notes_error::InsufficientPoolNotesError;
        let consensus = ConsensusError::from(InsufficientPoolNotesError::new(14, 250));
        let sdk_err = SdkError::from(consensus);
        let err = TaskError::from(sdk_err);
        assert!(
            matches!(
                err,
                TaskError::ShieldedInsufficientPoolNotes {
                    current_count: 14,
                    minimum_required: 250,
                    ..
                }
            ),
            "Expected ShieldedInsufficientPoolNotes, got: {err:?}"
        );
    }

    #[test]
    fn from_sdk_error_insufficient_pool_notes_via_broadcast() {
        use dash_sdk::dpp::consensus::state::shielded::insufficient_pool_notes_error::InsufficientPoolNotesError;
        let consensus = ConsensusError::from(InsufficientPoolNotesError::new(14, 250));
        let broadcast_err = dash_sdk::error::StateTransitionBroadcastError {
            code: 40300,
            message: "insufficient pool notes".to_string(),
            cause: Some(consensus),
        };
        let sdk_err = SdkError::StateTransitionBroadcastError(broadcast_err);
        let err = TaskError::from(sdk_err);
        assert!(
            matches!(
                err,
                TaskError::ShieldedInsufficientPoolNotes {
                    current_count: 14,
                    minimum_required: 250,
                    ..
                }
            ),
            "Expected ShieldedInsufficientPoolNotes, got: {err:?}"
        );
    }

    #[test]
    fn insufficient_pool_notes_display_is_user_friendly() {
        use dash_sdk::dpp::consensus::state::shielded::insufficient_pool_notes_error::InsufficientPoolNotesError;
        let consensus = ConsensusError::from(InsufficientPoolNotesError::new(14, 250));
        let sdk_err = SdkError::from(consensus);
        let err = TaskError::from(sdk_err);
        let msg = err.to_string();
        assert!(
            msg.contains("try again later"),
            "Expected actionable guidance, got: {msg}"
        );
        assert!(
            !msg.contains("14") && !msg.contains("250"),
            "Expected no technical counts in user message, got: {msg}"
        );
    }

    #[test]
    fn shielded_broadcast_error_detects_pool_notes() {
        use dash_sdk::dpp::consensus::state::shielded::insufficient_pool_notes_error::InsufficientPoolNotesError;
        let consensus = ConsensusError::from(InsufficientPoolNotesError::new(14, 250));
        let broadcast_err = dash_sdk::error::StateTransitionBroadcastError {
            code: 40300,
            message: "insufficient pool notes".to_string(),
            cause: Some(consensus),
        };
        let sdk_err = SdkError::StateTransitionBroadcastError(broadcast_err);
        let err = shielded_broadcast_error(sdk_err);
        assert!(
            matches!(
                err,
                TaskError::ShieldedInsufficientPoolNotes {
                    current_count: 14,
                    minimum_required: 250,
                    ..
                }
            ),
            "Expected ShieldedInsufficientPoolNotes, got: {err:?}"
        );
    }

    #[test]
    fn shielded_broadcast_error_falls_back_for_other_errors() {
        let sdk_err = SdkError::Generic("some broadcast error".to_string());
        let err = shielded_broadcast_error(sdk_err);
        assert!(
            matches!(err, TaskError::ShieldedBroadcastFailed { .. }),
            "Expected ShieldedBroadcastFailed, got: {err:?}"
        );
    }

    #[test]
    fn shielded_build_error_produces_anchor_mismatch_variant() {
        let detail =
            "Shielded transaction build error: failed to add spend: AnchorMismatch".to_string();
        let err = shielded_build_error(detail);
        assert!(
            matches!(err, TaskError::ShieldedAnchorMismatch { .. }),
            "Expected ShieldedAnchorMismatch, got: {err:?}"
        );
    }

    #[test]
    fn shielded_anchor_mismatch_display() {
        let err = TaskError::ShieldedAnchorMismatch {
            detail: "test".into(),
        };
        let msg = err.to_string();
        assert!(
            msg.contains("try again"),
            "Expected actionable guidance, got: {msg}"
        );
        assert!(
            !msg.contains("sync") && !msg.contains("anchor"),
            "Expected no ZK jargon in user message, got: {msg}"
        );
    }

    /// The user entered nothing, so the refusal must not ask for an amount.
    #[test]
    fn existing_funding_below_the_network_fee_is_refused_with_what_to_do_instead() {
        use crate::model::asset_lock::confirmed_funding_for_test;
        let tracked = [
            confirmed_funding_for_test(1, 50_500),
            confirmed_funding_for_test(2, 5_237),
        ];
        let error =
            ensure_existing_funding_covers_network_fee(&tracked, &tracked[1].out_point, Ok(50_500))
                .expect_err("a funding transaction below the network fee must be refused");
        assert!(
            matches!(
                error,
                TaskError::ExistingFundingBelowNetworkFee {
                    amount_duffs: 5_237,
                    minimum_duffs: 50_500,
                }
            ),
            "expected ExistingFundingBelowNetworkFee, got: {error:?}"
        );
        assert_eq!(
            error.to_string(),
            "This funding is too small to cover the network fee of 0.000505 DASH. \
             Choose a larger one, or use a different funding method."
        );
    }

    /// A saved top-up funding transaction must be for the identity it pays: an
    /// index-less one records it, a bound one holds the identity's slot, and
    /// any other purpose is refused before the unlock prompt.
    #[test]
    fn saved_top_up_funding_is_checked_against_the_identity_it_pays() {
        use crate::model::asset_lock::confirmed_funding_for_test;
        use platform_wallet::AssetLockFundingType;

        let identity = dash_sdk::platform::Identifier::from([7; 32]);
        let other = dash_sdk::platform::Identifier::from([8; 32]);
        let check = |lock: &TrackedAssetLock, wallet_index| {
            ensure_existing_funding_pays_identity(
                std::slice::from_ref(lock),
                &lock.out_point,
                identity,
                wallet_index,
            )
        };
        let mut unbound = confirmed_funding_for_test(1, 50_500);
        unbound.funding_type = AssetLockFundingType::IdentityTopUpNotBound;

        // Recorded for nobody, e.g. recovered from the chain.
        let error = check(&unbound, None).expect_err("no identity recorded");
        assert!(matches!(error, TaskError::AssetLockWithoutIdentity { .. }));

        // Recorded for another identity.
        unbound.identity_recipient = Some(other);
        let error = check(&unbound, None).expect_err("another identity recorded");
        assert!(matches!(
            error,
            TaskError::AssetLockForAnotherIdentity { .. }
        ));

        // Recorded for this identity, on either route.
        unbound.identity_recipient = Some(identity);
        assert!(check(&unbound, None).is_ok());
        assert!(check(&unbound, Some(3)).is_ok());

        // A bound top-up funding holds one wallet slot: only that slot's
        // identity may use it.
        let bound = confirmed_funding_for_test(2, 50_500);
        assert_eq!(bound.funding_type, AssetLockFundingType::IdentityTopUp);
        assert!(check(&bound, Some(bound.identity_index)).is_ok());
        for wrong_slot in [Some(bound.identity_index + 1), None] {
            let error = check(&bound, wrong_slot).expect_err("another slot's funding");
            assert!(
                matches!(error, TaskError::AssetLockForAnotherIdentity { .. }),
                "{error:?}"
            );
        }

        // Funding saved for another purpose cannot top up an identity.
        let mut registration = confirmed_funding_for_test(3, 50_500);
        registration.funding_type = AssetLockFundingType::IdentityRegistration;
        let error = check(&registration, Some(registration.identity_index))
            .expect_err("a registration funding");
        assert!(matches!(
            error,
            TaskError::AssetLockForAnotherIdentity { .. }
        ));

        // An untracked outpoint is not judged here.
        assert!(
            ensure_existing_funding_pays_identity(&[], &unbound.out_point, identity, None).is_ok()
        );
    }

    /// A saved funding transaction of an earlier top-up that is not used up
    /// holds the next funding back; one for another identity, or used up, does
    /// not.
    #[test]
    fn an_unfinished_top_up_funding_holds_back_a_new_one_for_the_same_identity() {
        use crate::model::asset_lock::confirmed_funding_for_test;
        use platform_wallet::AssetLockFundingType;
        use platform_wallet::wallet::asset_lock::tracked::AssetLockStatus;

        let identity = dash_sdk::platform::Identifier::from([7; 32]);
        let mut saved = confirmed_funding_for_test(1, 50_500);
        saved.funding_type = AssetLockFundingType::IdentityTopUpNotBound;
        saved.identity_recipient = Some(identity);
        assert_eq!(
            unresolved_top_up_funding(std::slice::from_ref(&saved), identity, None, None),
            Some(saved.out_point)
        );
        assert_eq!(
            unresolved_top_up_funding(
                std::slice::from_ref(&saved),
                dash_sdk::platform::Identifier::from([8; 32]),
                None,
                None
            ),
            None
        );
        // Used up, or recovered as used after an "already used" report: it
        // can no longer be resumed, so it must not hold a new funding back.
        for finished in [
            AssetLockStatus::Consumed,
            AssetLockStatus::RecoveredFromChain,
        ] {
            saved.status = finished;
            assert_eq!(
                unresolved_top_up_funding(&[saved.clone()], identity, None, None),
                None
            );
        }
        saved.status = AssetLockStatus::Built;
        saved.identity_recipient = None;
        assert_eq!(
            unresolved_top_up_funding(&[saved], identity, None, None),
            None
        );
    }

    /// An unfinished saved funding held by one wallet holds a new funding back
    /// whichever wallet pays, the identity's own wallet included.
    #[test]
    fn a_saved_funding_in_another_wallet_holds_back_a_payment_from_the_owner() {
        use crate::model::asset_lock::confirmed_funding_for_test;
        use platform_wallet::AssetLockFundingType;

        let (owner, holder) = ([1u8; 32], [2u8; 32]);
        let identity = dash_sdk::platform::Identifier::from([7; 32]);
        let mut saved = confirmed_funding_for_test(1, 50_500);
        saved.funding_type = AssetLockFundingType::IdentityTopUpNotBound;
        saved.identity_recipient = Some(identity);
        let wallets = vec![(owner, Vec::new()), (holder, vec![saved.clone()])];

        assert_eq!(
            unresolved_top_up_funding_in(&wallets, identity, None, None),
            Some((holder, saved.out_point))
        );
        assert_eq!(
            unresolved_top_up_funding_in(
                &wallets,
                dash_sdk::platform::Identifier::from([8; 32]),
                None,
                None
            ),
            None
        );
    }

    /// An unfinished top-up of an identity through its own wallet leaves a
    /// funding bound to the identity's slot, recording no identity. It holds
    /// back a new funding whichever wallet pays; a funding at the same slot of
    /// an unrelated wallet, another slot, or a used one does not.
    #[test]
    fn a_bound_funding_at_the_owners_slot_holds_back_a_new_one() {
        use crate::model::asset_lock::confirmed_funding_for_test;
        use platform_wallet::AssetLockFundingType;
        use platform_wallet::wallet::asset_lock::tracked::AssetLockStatus;

        let (owner, payer, unrelated) = ([1u8; 32], [2u8; 32], [3u8; 32]);
        let identity = dash_sdk::platform::Identifier::from([7; 32]);
        let mut bound = confirmed_funding_for_test(1, 50_500);
        assert_eq!(bound.funding_type, AssetLockFundingType::IdentityTopUp);
        bound.identity_index = 4;
        bound.status = AssetLockStatus::Broadcast;
        let link = Some((owner, 4));

        let held = vec![(payer, Vec::new()), (owner, vec![bound.clone()])];
        assert_eq!(
            unresolved_top_up_funding_in(&held, identity, link, None),
            Some((owner, bound.out_point))
        );
        // The same slot in a wallet that does not hold the identity.
        let elsewhere = vec![(owner, Vec::new()), (unrelated, vec![bound.clone()])];
        assert_eq!(
            unresolved_top_up_funding_in(&elsewhere, identity, link, None),
            None
        );
        // An identity of no loaded wallet, or another slot of its wallet.
        assert_eq!(
            unresolved_top_up_funding_in(&held, identity, None, None),
            None
        );
        assert_eq!(
            unresolved_top_up_funding_in(&held, identity, Some((owner, 5)), None),
            None
        );
        bound.status = AssetLockStatus::Consumed;
        assert_eq!(
            unresolved_top_up_funding(std::slice::from_ref(&bound), identity, Some(4), None),
            None
        );
        // A funding saved for registration at that slot is not a top-up's.
        bound.status = AssetLockStatus::Broadcast;
        bound.funding_type = AssetLockFundingType::IdentityRegistration;
        assert_eq!(
            unresolved_top_up_funding(std::slice::from_ref(&bound), identity, Some(4), None),
            None
        );
    }

    /// A saved funding below the network fee minimum can never finish the
    /// top-up, so it does not hold a new one back; one at the minimum does, and
    /// so does any while the minimum is unknown.
    #[test]
    fn a_funding_below_the_network_fee_does_not_hold_back_a_new_one() {
        use crate::model::asset_lock::confirmed_funding_for_test;
        use platform_wallet::AssetLockFundingType;

        let identity = dash_sdk::platform::Identifier::from([7; 32]);
        let minimum = Some(50_500);
        let bound = |amount| {
            let mut lock = confirmed_funding_for_test(1, amount);
            lock.identity_index = 4;
            lock
        };
        let unbound = |amount| {
            let mut lock = confirmed_funding_for_test(2, amount);
            lock.funding_type = AssetLockFundingType::IdentityTopUpNotBound;
            lock.identity_recipient = Some(identity);
            lock
        };
        for lock in [bound(5_237), unbound(5_237)] {
            let tracked = std::slice::from_ref(&lock);
            assert_eq!(
                unresolved_top_up_funding(tracked, identity, Some(4), minimum),
                None
            );
            assert_eq!(
                unresolved_top_up_funding(tracked, identity, Some(4), None),
                Some(lock.out_point)
            );
        }
        for lock in [bound(50_500), unbound(50_500)] {
            assert_eq!(
                unresolved_top_up_funding(std::slice::from_ref(&lock), identity, Some(4), minimum),
                Some(lock.out_point)
            );
        }
    }

    /// Saved funding bound to wallet slot n pays only the identity at slot n of
    /// the paying wallet itself, not an identity of another wallet that sits
    /// at the same slot.
    #[test]
    fn a_bound_saved_funding_is_judged_by_the_paying_wallets_own_slot_only() {
        use crate::model::asset_lock::confirmed_funding_for_test;

        let paying = [1u8; 32];
        let other_wallet = [2u8; 32];
        let identity = dash_sdk::platform::Identifier::from([7; 32]);
        let bound = confirmed_funding_for_test(1, 50_500);
        let slot = bound.identity_index;

        let own = own_identity_slot(Some((paying, slot)), &paying);
        let foreign = own_identity_slot(Some((other_wallet, slot)), &paying);
        assert_eq!(own, Some(slot));
        assert_eq!(foreign, None);
        assert_eq!(own_identity_slot(None, &paying), None);

        let check = |wallet_index| {
            ensure_existing_funding_pays_identity(
                std::slice::from_ref(&bound),
                &bound.out_point,
                identity,
                wallet_index,
            )
        };
        assert!(check(own).is_ok());
        assert!(matches!(
            check(foreign),
            Err(TaskError::AssetLockForAnotherIdentity { .. })
        ));
    }

    /// The refusals of this round read as plain advice and carry what they name.
    #[test]
    fn saved_funding_refusals_ask_for_the_saved_funding_not_a_new_payment() {
        let identity = dash_sdk::platform::Identifier::from([7; 32]);
        let held = TaskError::IdentityTopUpFundingExists {
            identity_id: identity,
            wallet: [3; 32],
            out_point: dashcore::OutPoint::null(),
        };
        assert!(held.to_string().contains("instead of paying again"));
        assert!(
            held.to_string()
                .contains(&identity.to_string(Encoding::Base58))
        );
        assert!(
            TaskError::AssetLockBuildNeedsIdentity
                .to_string()
                .contains("must name the identity it pays")
        );
    }

    /// A funding equal to the fee is accepted, and one the wallet does not
    /// track is not judged here.
    #[test]
    fn existing_funding_that_covers_the_fee_or_is_not_tracked_passes() {
        use crate::model::asset_lock::confirmed_funding_for_test;
        let tracked = [
            confirmed_funding_for_test(1, 50_500),
            confirmed_funding_for_test(2, 5_237),
        ];
        let not_tracked = confirmed_funding_for_test(3, 1).out_point;
        for out_point in [tracked[0].out_point, not_tracked] {
            assert!(
                ensure_existing_funding_covers_network_fee(&tracked, &out_point, Ok(50_500))
                    .is_ok(),
                "{out_point} must pass"
            );
        }
    }

    #[test]
    fn asset_lock_amount_below_network_fee_display_names_the_amount_to_enter() {
        let message = TaskError::AssetLockAmountBelowNetworkFee {
            amount_duffs: 5_237,
            minimum_duffs: 50_500,
        }
        .to_string();
        assert_eq!(
            message,
            "This amount is too small to cover the network fee. \
             Enter at least 0.000505 DASH and try again."
        );
    }

    #[test]
    fn from_sdk_error_asset_lock_outpoint_insufficient_balance_via_consensus() {
        use dash_sdk::dpp::consensus::basic::identity::IdentityAssetLockTransactionOutPointNotEnoughBalanceError;
        let consensus = ConsensusError::from(
            IdentityAssetLockTransactionOutPointNotEnoughBalanceError::new(
                dashcore::Txid::from_byte_array([0u8; 32]),
                0,
                100_000_000,
                100_000_000,
                241_000_000,
            ),
        );
        let sdk_err = SdkError::from(consensus);
        let err = TaskError::from(sdk_err);
        assert!(
            matches!(
                err,
                TaskError::AssetLockOutPointInsufficientBalance {
                    available: 100_000_000,
                    required: 241_000_000,
                    ..
                }
            ),
            "Expected AssetLockOutPointInsufficientBalance, got: {err:?}"
        );
    }

    #[test]
    fn from_sdk_error_asset_lock_outpoint_already_consumed_via_consensus() {
        use dash_sdk::dpp::consensus::basic::identity::IdentityAssetLockTransactionOutPointAlreadyConsumedError;
        let consensus = ConsensusError::from(
            IdentityAssetLockTransactionOutPointAlreadyConsumedError::new(
                dashcore::Txid::from_byte_array([0u8; 32]),
                0,
            ),
        );
        let err = TaskError::from(SdkError::from(consensus));
        assert!(
            matches!(err, TaskError::AssetLockOutPointAlreadyConsumed { .. }),
            "Expected AssetLockOutPointAlreadyConsumed, got: {err:?}"
        );
    }

    #[test]
    fn asset_lock_outpoint_already_consumed_display_is_actionable_and_non_retryable() {
        use dash_sdk::dpp::consensus::basic::identity::IdentityAssetLockTransactionOutPointAlreadyConsumedError;
        let consensus = ConsensusError::from(
            IdentityAssetLockTransactionOutPointAlreadyConsumedError::new(
                dashcore::Txid::from_byte_array([0u8; 32]),
                0,
            ),
        );
        let message = TaskError::from(SdkError::from(consensus)).to_string();
        assert!(
            message.contains("different deposit") && message.contains("new deposit"),
            "Expected an alternative funding action, got: {message}"
        );
        assert!(
            !message.to_lowercase().contains("retry"),
            "A permanently consumed deposit must not suggest retrying: {message}"
        );
    }

    #[test]
    fn from_sdk_error_asset_lock_outpoint_insufficient_balance_via_broadcast() {
        use dash_sdk::dpp::consensus::basic::identity::IdentityAssetLockTransactionOutPointNotEnoughBalanceError;
        let consensus = ConsensusError::from(
            IdentityAssetLockTransactionOutPointNotEnoughBalanceError::new(
                dashcore::Txid::from_byte_array([0u8; 32]),
                0,
                500_000_000,
                200_000_000,
                400_000_000,
            ),
        );
        let broadcast_err = dash_sdk::error::StateTransitionBroadcastError {
            code: 40100,
            message: "not enough balance".to_string(),
            cause: Some(consensus),
        };
        let sdk_err = SdkError::StateTransitionBroadcastError(broadcast_err);
        let err = TaskError::from(sdk_err);
        assert!(
            matches!(
                err,
                TaskError::AssetLockOutPointInsufficientBalance {
                    available: 200_000_000,
                    required: 400_000_000,
                    ..
                }
            ),
            "Expected AssetLockOutPointInsufficientBalance, got: {err:?}"
        );
    }

    #[test]
    fn asset_lock_outpoint_insufficient_balance_display_includes_amounts() {
        use dash_sdk::dpp::consensus::basic::identity::IdentityAssetLockTransactionOutPointNotEnoughBalanceError;
        let consensus = ConsensusError::from(
            IdentityAssetLockTransactionOutPointNotEnoughBalanceError::new(
                dashcore::Txid::from_byte_array([0u8; 32]),
                0,
                100_000_000_000,
                100_000_000_000,
                241_000_000_000,
            ),
        );
        let sdk_err = SdkError::from(consensus);
        let err = TaskError::from(sdk_err);
        let msg = err.to_string();
        assert!(
            msg.contains("DASH"),
            "Expected DASH amounts in message, got: {msg}"
        );
        assert!(
            msg.contains("funding source"),
            "Expected actionable guidance in message, got: {msg}"
        );
    }

    #[test]
    fn shielded_broadcast_error_detects_address_not_enough_funds() {
        use dash_sdk::dpp::address_funds::PlatformAddress;
        use dash_sdk::dpp::consensus::state::address_funds::AddressNotEnoughFundsError;
        let address = PlatformAddress::P2pkh([0u8; 20]);
        let consensus = ConsensusError::from(AddressNotEnoughFundsError::new(
            address,
            63_766_741_300,
            100_000_000_000,
        ));
        let broadcast_err = dash_sdk::error::StateTransitionBroadcastError {
            code: 40300,
            message: "address not enough funds".to_string(),
            cause: Some(consensus),
        };
        let sdk_err = SdkError::StateTransitionBroadcastError(broadcast_err);
        let err = shielded_broadcast_error(sdk_err);
        assert!(
            matches!(
                err,
                TaskError::ShieldedAddressInsufficientFunds {
                    available: 63_766_741_300,
                    required: 100_000_000_000,
                    ..
                }
            ),
            "Expected ShieldedAddressInsufficientFunds, got: {err:?}"
        );
    }

    #[test]
    fn shielded_address_insufficient_funds_display_includes_amounts() {
        use dash_sdk::dpp::address_funds::PlatformAddress;
        use dash_sdk::dpp::consensus::state::address_funds::AddressNotEnoughFundsError;
        let address = PlatformAddress::P2pkh([0u8; 20]);
        let consensus = ConsensusError::from(AddressNotEnoughFundsError::new(
            address,
            63_766_741_300,
            100_000_000_000,
        ));
        let sdk_err = SdkError::from(consensus);
        let err = shielded_broadcast_error(sdk_err);
        let msg = err.to_string();
        assert!(
            msg.contains("DASH"),
            "Expected DASH amounts in message, got: {msg}"
        );
        assert!(
            msg.contains("locking more funds"),
            "Expected actionable guidance in message, got: {msg}"
        );
    }

    // ─── QA-added tests (edge cases not covered by the 5 new tests) ───────────

    /// Requirement: Unavailable without a typed transport cause → DapiUnavailable variant.
    #[test]
    fn qa_dapi_grpc_unavailable_non_timeout_classifies_as_dapi_unavailable() {
        let status = dash_sdk::dapi_grpc::tonic::Status::unavailable("service is down");
        let dapi_err = DapiClientError::Transport(TransportError::Grpc(status));
        let sdk_err = SdkError::DapiClientError(dapi_err);
        let err = TaskError::from(sdk_err);
        assert!(
            matches!(err, TaskError::DapiUnavailable { .. }),
            "Expected DapiUnavailable, got: {err:?}"
        );
        let msg = err.to_string();
        assert!(
            msg.contains("temporarily unavailable"),
            "Expected unavailable message without timeout text, got: {msg}"
        );
        assert!(
            msg.contains("Please retry"),
            "Expected retry hint, got: {msg}"
        );
    }

    /// Requirement: ResourceExhausted → DapiResourceExhausted variant.
    #[test]
    fn qa_dapi_grpc_resource_exhausted_classifies_as_dapi_resource_exhausted() {
        let status = dash_sdk::dapi_grpc::tonic::Status::resource_exhausted("rate limit");
        let dapi_err = DapiClientError::Transport(TransportError::Grpc(status));
        let sdk_err = SdkError::DapiClientError(dapi_err);
        let err = TaskError::from(sdk_err);
        assert!(
            matches!(err, TaskError::DapiResourceExhausted { .. }),
            "Expected DapiResourceExhausted, got: {err:?}"
        );
        let msg = err.to_string();
        assert!(
            msg.contains("overloaded"),
            "Expected overloaded message, got: {msg}"
        );
    }

    /// Requirement: Unauthenticated → DapiAccessDenied variant.
    #[test]
    fn qa_dapi_grpc_unauthenticated_classifies_as_dapi_access_denied() {
        let status = dash_sdk::dapi_grpc::tonic::Status::unauthenticated("invalid token");
        let dapi_err = DapiClientError::Transport(TransportError::Grpc(status));
        let sdk_err = SdkError::DapiClientError(dapi_err);
        let err = TaskError::from(sdk_err);
        assert!(
            matches!(err, TaskError::DapiAccessDenied { .. }),
            "Expected DapiAccessDenied, got: {err:?}"
        );
        let msg = err.to_string();
        assert!(
            msg.contains("denied") || msg.contains("Access"),
            "Expected access denied message, got: {msg}"
        );
    }

    /// Requirement: NoAvailableAddressesToRetry → DapiAllAddressesExhausted variant.
    #[test]
    fn qa_dapi_no_available_addresses_to_retry_classifies_as_all_exhausted() {
        let inner_status = dash_sdk::dapi_grpc::tonic::Status::unavailable("connection refused");
        let inner_transport = TransportError::Grpc(inner_status);
        let dapi_err = DapiClientError::NoAvailableAddressesToRetry(Box::new(inner_transport));
        let sdk_err = SdkError::DapiClientError(dapi_err);
        let err = TaskError::from(sdk_err);
        assert!(
            matches!(err, TaskError::DapiAllAddressesExhausted { .. }),
            "Expected DapiAllAddressesExhausted, got: {err:?}"
        );
        let msg = err.to_string();
        assert!(
            msg.contains("unreachable") || msg.contains("unavailable"),
            "Expected unreachable message, got: {msg}"
        );
        assert!(
            msg.contains("retry") || msg.contains("wait"),
            "Expected retry hint, got: {msg}"
        );
        assert!(msg.contains("Settings"), "{msg}");
        assert!(msg.contains("Refresh DAPI endpoints"), "{msg}");
    }

    /// Requirement: gRPC Internal with "already exists" → DapiInternalError variant.
    #[test]
    fn qa_dapi_grpc_internal_already_exists_classifies_as_dapi_internal_error() {
        let status =
            dash_sdk::dapi_grpc::tonic::Status::internal("storage: document: already exists");
        let dapi_err = DapiClientError::Transport(TransportError::Grpc(status));
        let sdk_err = SdkError::DapiClientError(dapi_err);
        let err = TaskError::from(sdk_err);
        assert!(
            matches!(err, TaskError::DapiInternalError { .. }),
            "Expected DapiInternalError, got: {err:?}"
        );
        let msg = err.to_string();
        assert!(
            !msg.contains("storage:"),
            "Must not expose gRPC storage prefix in user message, got: {msg}"
        );
        assert!(
            msg.contains("internal error"),
            "Expected internal error message, got: {msg}"
        );
    }

    /// Requirement: gRPC Internal with "duplicate" but NOT identity-key keywords
    /// should classify as DapiInternalError, not DuplicateIdentityPublicKey.
    #[test]
    fn qa_dapi_grpc_internal_duplicate_without_identity_key_classifies_as_internal() {
        let status = dash_sdk::dapi_grpc::tonic::Status::internal("duplicate document found");
        let dapi_err = DapiClientError::Transport(TransportError::Grpc(status));
        let sdk_err = SdkError::DapiClientError(dapi_err);
        let err = TaskError::from(sdk_err);
        assert!(
            !matches!(err, TaskError::DuplicateIdentityPublicKey { .. }),
            "DuplicateIdentityPublicKey should only be set for identity key duplicates, got: {err:?}"
        );
        assert!(
            matches!(err, TaskError::DapiInternalError { .. }),
            "Expected DapiInternalError, got: {err:?}"
        );
    }

    /// Requirement: a typed connection-refused error maps to the connection failure message.
    #[test]
    fn qa_dapi_grpc_unavailable_connect_error_classifies_as_dapi_connection_refused() {
        let status = Status::from_error(Box::new(ConnectError(Box::new(io::Error::from(
            io::ErrorKind::ConnectionRefused,
        )))));
        let dapi_err = DapiClientError::Transport(TransportError::Grpc(status));
        let sdk_err = SdkError::DapiClientError(dapi_err);
        let err = TaskError::from(sdk_err);
        assert!(
            matches!(err, TaskError::DapiConnectionRefused { .. }),
            "Expected DapiConnectionRefused, got: {err:?}"
        );
        let msg = err.to_string();
        assert!(
            msg.contains("Could not reach"),
            "Expected 'Could not reach' message for connection refused, got: {msg}"
        );
        assert!(
            !msg.contains("timed out"),
            "Connection refused should NOT say 'timed out', got: {msg}"
        );
    }

    // ─── Token validation consensus error tests ──────────────────────────────

    #[test]
    fn from_sdk_error_invalid_token_name_character_via_consensus() {
        let consensus = ConsensusError::from(InvalidTokenNameCharacterError::new(
            "singular form".to_string(),
            "token lklimek".to_string(),
        ));
        let sdk_err = SdkError::from(consensus);
        let err = TaskError::from(sdk_err);
        assert!(matches!(err, TaskError::InvalidTokenNameCharacter { .. }));
    }

    #[test]
    fn from_sdk_error_invalid_token_name_character_via_broadcast() {
        let consensus = ConsensusError::from(InvalidTokenNameCharacterError::new(
            "singular form".to_string(),
            "bad name".to_string(),
        ));
        let broadcast_err = dash_sdk::error::StateTransitionBroadcastError {
            code: 10201,
            message: "invalid token name character".to_string(),
            cause: Some(consensus),
        };
        let sdk_err = SdkError::StateTransitionBroadcastError(broadcast_err);
        let err = TaskError::from(sdk_err);
        assert!(matches!(err, TaskError::InvalidTokenNameCharacter { .. }));
    }

    #[test]
    fn invalid_token_name_character_display_is_user_friendly() {
        let consensus = ConsensusError::from(InvalidTokenNameCharacterError::new(
            "singular form".to_string(),
            "bad\tname".to_string(),
        ));
        let sdk_err = SdkError::from(consensus);
        let err = TaskError::from(sdk_err);
        let msg = err.to_string();
        assert!(
            msg.contains("badname"),
            "Expected escaped token name in message, got: {msg}"
        );
        assert!(
            msg.contains("rename"),
            "Expected actionable guidance, got: {msg}"
        );
    }

    #[test]
    fn from_sdk_error_invalid_token_name_length_via_consensus() {
        let consensus =
            ConsensusError::from(InvalidTokenNameLengthError::new(2, 3, 24, "singular form"));
        let sdk_err = SdkError::from(consensus);
        let err = TaskError::from(sdk_err);
        assert!(
            matches!(
                err,
                TaskError::InvalidTokenNameLength {
                    actual: 2,
                    min: 3,
                    max: 24,
                    ..
                }
            ),
            "Expected InvalidTokenNameLength, got: {err:?}"
        );
    }

    #[test]
    fn from_sdk_error_invalid_token_name_length_via_broadcast() {
        let consensus =
            ConsensusError::from(InvalidTokenNameLengthError::new(50, 3, 24, "singular form"));
        let broadcast_err = dash_sdk::error::StateTransitionBroadcastError {
            code: 10202,
            message: "invalid token name length".to_string(),
            cause: Some(consensus),
        };
        let sdk_err = SdkError::StateTransitionBroadcastError(broadcast_err);
        let err = TaskError::from(sdk_err);
        assert!(matches!(err, TaskError::InvalidTokenNameLength { .. }));
    }

    #[test]
    fn invalid_token_name_length_display_is_user_friendly() {
        let consensus =
            ConsensusError::from(InvalidTokenNameLengthError::new(2, 3, 24, "singular form"));
        let sdk_err = SdkError::from(consensus);
        let err = TaskError::from(sdk_err);
        let msg = err.to_string();
        assert!(msg.contains("2"), "Expected actual length, got: {msg}");
        assert!(msg.contains("3"), "Expected min length, got: {msg}");
        assert!(msg.contains("24"), "Expected max length, got: {msg}");
        assert!(
            msg.contains("adjust"),
            "Expected actionable guidance, got: {msg}"
        );
    }

    /// Platform measures token names and language codes in UTF-8 bytes.
    #[test]
    fn invalid_token_name_length_counts_utf8_bytes() {
        let consensus =
            ConsensusError::from(InvalidTokenNameLengthError::new(30, 3, 25, "singular form"));
        let msg = TaskError::from(SdkError::from(consensus)).to_string();
        assert!(msg.contains("singular form"), "{msg}");
        assert!(msg.contains("30 UTF-8 bytes"), "{msg}");
        assert!(msg.contains("3 to 25 UTF-8 bytes"), "{msg}");
    }

    #[test]
    fn from_sdk_error_invalid_token_language_code_via_consensus() {
        let consensus =
            ConsensusError::from(InvalidTokenLanguageCodeError::new("zz_FAKE".to_string()));
        let sdk_err = SdkError::from(consensus);
        let err = TaskError::from(sdk_err);
        assert!(matches!(err, TaskError::InvalidTokenLanguageCode { .. }));
    }

    #[test]
    fn from_sdk_error_invalid_token_language_code_via_broadcast() {
        let consensus = ConsensusError::from(InvalidTokenLanguageCodeError::new("xx".to_string()));
        let broadcast_err = dash_sdk::error::StateTransitionBroadcastError {
            code: 10203,
            message: "invalid language code".to_string(),
            cause: Some(consensus),
        };
        let sdk_err = SdkError::StateTransitionBroadcastError(broadcast_err);
        let err = TaskError::from(sdk_err);
        assert!(matches!(err, TaskError::InvalidTokenLanguageCode { .. }));
    }

    #[test]
    fn invalid_token_language_code_display_is_user_friendly() {
        let consensus =
            ConsensusError::from(InvalidTokenLanguageCodeError::new("zz_FAKE".to_string()));
        let sdk_err = SdkError::from(consensus);
        let err = TaskError::from(sdk_err);
        let msg = err.to_string();
        assert!(
            msg.contains("zz_FAKE"),
            "Expected language code in message, got: {msg}"
        );
        assert!(
            msg.contains("en") || msg.contains("fr"),
            "Expected example codes, got: {msg}"
        );
    }

    #[test]
    fn from_sdk_error_token_decimals_over_limit_via_consensus() {
        let consensus = ConsensusError::from(DecimalsOverLimitError::new(20, 8));
        let sdk_err = SdkError::from(consensus);
        let err = TaskError::from(sdk_err);
        assert!(
            matches!(
                err,
                TaskError::TokenDecimalsOverLimit {
                    decimals: 20,
                    max_decimals: 8,
                    ..
                }
            ),
            "Expected TokenDecimalsOverLimit, got: {err:?}"
        );
    }

    #[test]
    fn from_sdk_error_token_decimals_over_limit_via_broadcast() {
        let consensus = ConsensusError::from(DecimalsOverLimitError::new(20, 8));
        let broadcast_err = dash_sdk::error::StateTransitionBroadcastError {
            code: 10204,
            message: "decimals over limit".to_string(),
            cause: Some(consensus),
        };
        let sdk_err = SdkError::StateTransitionBroadcastError(broadcast_err);
        let err = TaskError::from(sdk_err);
        assert!(matches!(err, TaskError::TokenDecimalsOverLimit { .. }));
    }

    #[test]
    fn token_decimals_over_limit_display_is_user_friendly() {
        let consensus = ConsensusError::from(DecimalsOverLimitError::new(20, 8));
        let sdk_err = SdkError::from(consensus);
        let err = TaskError::from(sdk_err);
        let msg = err.to_string();
        assert!(msg.contains("20"), "Expected decimals value, got: {msg}");
        assert!(msg.contains("8"), "Expected max decimals, got: {msg}");
        assert!(
            msg.contains("smaller value"),
            "Expected actionable guidance, got: {msg}"
        );
    }

    #[test]
    fn from_sdk_error_invalid_token_base_supply_via_consensus() {
        let consensus = ConsensusError::from(InvalidTokenBaseSupplyError::new(u64::MAX));
        let sdk_err = SdkError::from(consensus);
        let err = TaskError::from(sdk_err);
        assert!(matches!(err, TaskError::InvalidTokenBaseSupply { .. }));
    }

    #[test]
    fn from_sdk_error_invalid_token_base_supply_via_broadcast() {
        let consensus = ConsensusError::from(InvalidTokenBaseSupplyError::new(u64::MAX));
        let broadcast_err = dash_sdk::error::StateTransitionBroadcastError {
            code: 10205,
            message: "invalid base supply".to_string(),
            cause: Some(consensus),
        };
        let sdk_err = SdkError::StateTransitionBroadcastError(broadcast_err);
        let err = TaskError::from(sdk_err);
        assert!(matches!(err, TaskError::InvalidTokenBaseSupply { .. }));
    }

    #[test]
    fn invalid_token_base_supply_display_is_user_friendly() {
        let consensus = ConsensusError::from(InvalidTokenBaseSupplyError::new(u64::MAX));
        let sdk_err = SdkError::from(consensus);
        let err = TaskError::from(sdk_err);
        let msg = err.to_string();
        assert!(
            msg.contains(&u64::MAX.to_string()),
            "Expected base supply value, got: {msg}"
        );
        assert!(
            msg.contains("smaller value"),
            "Expected actionable guidance, got: {msg}"
        );
    }

    // ─── New token error tests ────────────────────────────────────────────────

    #[test]
    fn test_token_no_perpetual_distribution_display() {
        let err = TaskError::TokenNoPerpetualDistribution;
        let msg = err.to_string();
        assert!(
            msg.contains("perpetual distribution"),
            "Expected perpetual distribution mention, got: {msg}"
        );
        assert!(
            msg.contains("no rewards to claim"),
            "Expected actionable info, got: {msg}"
        );
    }

    #[test]
    fn test_recipient_identity_not_found_from_consensus_error() {
        use dash_sdk::dpp::consensus::state::identity::RecipientIdentityDoesNotExistError;
        let recipient_id = Identifier::random();
        let expected_id_str = recipient_id.to_string(Encoding::Base58);
        let consensus = ConsensusError::from(RecipientIdentityDoesNotExistError::new(recipient_id));
        let broadcast_err = dash_sdk::error::StateTransitionBroadcastError {
            code: 40216,
            message: "recipient identity does not exist".to_string(),
            cause: Some(consensus),
        };
        let sdk_err = SdkError::StateTransitionBroadcastError(broadcast_err);
        let err = TaskError::from(sdk_err);
        assert!(
            matches!(
                err,
                TaskError::TokenRecipientIdentityNotFound {
                    ref recipient_id,
                    ..
                } if *recipient_id == expected_id_str
            ),
            "Expected TokenRecipientIdentityNotFound with correct id, got: {err:?}"
        );
        // Source chain must be preserved so the collapsible details panel / logs
        // retain the full technical context.
        assert!(
            std::error::Error::source(&err).is_some(),
            "Expected source chain to be preserved, got None"
        );
        let msg = err.to_string();
        assert!(
            msg.contains(&expected_id_str),
            "Expected recipient id in message, got: {msg}"
        );
        assert!(
            msg.contains("does not exist"),
            "Expected existence message, got: {msg}"
        );
    }

    /// mn-live-qa Bug 2: a masternode load that resolves to no node on chain must
    /// surface a node-specific message — never the generic identity-not-found
    /// copy, whose "ID or name" wording is wrong for a ProTxHash load form.
    #[test]
    fn masternode_not_found_message_is_node_specific() {
        let node_msg = TaskError::MasternodeNotFound {
            identity_id: Identifier::random(),
        }
        .to_string();
        assert!(
            node_msg.contains("masternode"),
            "Expected a masternode-specific message, got: {node_msg}"
        );
        let generic_msg = TaskError::IdentityNotFound.to_string();
        assert!(
            !node_msg.contains("ID or name"),
            "The node message must not reuse the generic identity 'ID or name' copy: {node_msg}"
        );
        assert_ne!(
            node_msg, generic_msg,
            "MasternodeNotFound must not reuse the IdentityNotFound message"
        );
    }

    #[test]
    fn raw_multiplier_refusal_mapping_requires_new_action() {
        use dash_sdk::dpp::consensus::state::document::document_action_fee_multiplier_not_tolerated_error::DocumentActionFeeMultiplierNotToleratedError;
        use dash_sdk::dpp::data_contract::document_type::action_fees::agreement::AgreedFeeMultiplier;
        let cause = DocumentActionFeeMultiplierNotToleratedError::new(
            "post".into(),
            "delete".into(),
            AgreedFeeMultiplier {
                known_permille: 1000,
                increase_tolerance_percent: 20,
            },
            1500,
        );
        let error = TaskError::from(broadcast_rejection(cause.into()));
        assert!(matches!(
            error,
            TaskError::DocumentActionFeeMultiplierRose { .. }
        ));
        let message = error.to_string();
        assert!(!message.contains("has been updated"));
        assert!(message.contains("new action"));
    }

    fn broadcast_rejection(cause: ConsensusError) -> SdkError {
        SdkError::StateTransitionBroadcastError(dash_sdk::error::StateTransitionBroadcastError {
            code: 1,
            message: "rejected".to_string(),
            cause: Some(cause),
        })
    }

    /// A missing or outdated fee agreement reads the same whether this app or
    /// the network refuses it, so the user gets one instruction for each.
    #[test]
    fn fee_agreement_refusals_read_the_same_locally_and_from_the_network() {
        use crate::model::fee_estimation::ActionFeeAgreementError;
        let source = || Box::new(SdkError::Generic("refused".to_string()));
        assert_eq!(
            TaskError::DocumentActionFeeNotAgreed {
                source_error: source()
            }
            .to_string(),
            ActionFeeAgreementError::NotConfirmed.to_string()
        );
        assert_eq!(
            TaskError::DocumentActionFeeChanged {
                source_error: source()
            }
            .to_string(),
            ActionFeeAgreementError::Outdated.to_string()
        );
    }

    /// The protocol-version-14 refusals of signing keys, key limits, contract
    /// fee claims and contract and document authoring map to their own
    /// variants, keep the SDK error as their source, and read as complete
    /// sentences free of protocol jargon.
    #[test]
    fn protocol_v14_consensus_errors_map_to_their_variants() {
        use dash_sdk::dpp::consensus::basic::contract_moderation::DocumentActionFeesWithoutModerationError;
        use dash_sdk::dpp::consensus::basic::data_contract::PreProgrammedDistributionAmountOverLimitError;
        use dash_sdk::dpp::consensus::basic::identity::{
            IdentityKeyLimitsUpdateEmptyError, IdentityPublicKeyLimitsNotAllowedError,
            InvalidIdentityPublicKeyBudgetError,
        };
        use dash_sdk::dpp::consensus::basic::token::InvalidTokenOncePerIdentityDistributionAmountError;
        use dash_sdk::dpp::consensus::signature::PublicKeyWithLimitsCannotUpdateKeyLimitsError;
        use dash_sdk::dpp::consensus::signature::{
            ContractBoundedKeyNonBatchError, ContractBoundedKeyOutOfBoundsError,
            PublicKeyBudgetExhaustedError, PublicKeyExpiredError,
        };
        use dash_sdk::dpp::consensus::state::contract_moderation::{
            ContractFeeClaimNotAllowedError, ContractFeesAlreadyClaimedThisEpochError,
            ContractFeesNothingToClaimError, ContractUserBannedError, ContractUserSuspendedError,
        };
        use dash_sdk::dpp::consensus::state::document::{
            document_action_fee_agreement_mismatch_error::DocumentActionFeeAgreementMismatchError,
            document_action_fee_agreement_not_set_error::DocumentActionFeeAgreementNotSetError,
            document_action_fee_multiplier_not_tolerated_error::DocumentActionFeeMultiplierNotToleratedError,
            document_immutable_property_changed_error::DocumentImmutablePropertyChangedError,
            referenced_document_type_not_deletable_error::ReferencedDocumentTypeNotDeletableError,
        };
        use dash_sdk::dpp::consensus::state::identity::gas_sponsor_insufficient_balance_error::GasSponsorInsufficientBalanceError;
        use dash_sdk::dpp::consensus::state::identity::identity_public_key_already_expired_error::IdentityPublicKeyAlreadyExpiredError;
        use dash_sdk::dpp::consensus::state::identity::identity_public_key_budget_exceeded_error::IdentityPublicKeyBudgetExceededError;
        use dash_sdk::dpp::consensus::state::identity::identity_public_key_is_disabled_error::IdentityPublicKeyIsDisabledError;
        use dash_sdk::dpp::consensus::state::identity::identity_public_key_limit_not_raised_error::IdentityPublicKeyLimitNotRaisedError;
        use dash_sdk::dpp::consensus::state::identity::identity_public_key_limit_not_set_error::{
            IdentityPublicKeyLimitNotSetError, KeyLimit,
        };
        use dash_sdk::dpp::consensus::state::token::{
            GasFeesPaidByNotAllowedError, InconsistentGasFeesPaidByInBatchError,
        };
        use dash_sdk::dpp::data_contract::document_type::action_fees::ContractFeePot;
        use dash_sdk::dpp::data_contract::document_type::action_fees::agreement::{
            AgreedFeeMultiplier, DocumentActionFeeAgreement,
        };
        use dash_sdk::dpp::data_contract::document_type::action_fees::{
            ActionFeePricing, DocumentActionFee,
        };
        use dash_sdk::dpp::identity::{Purpose, SecurityLevel};
        use dash_sdk::dpp::tokens::gas_fees_paid_by::GasFeesPaidBy;

        let (contract_id, identity_id) = (Identifier::random(), Identifier::random());
        let fee = DocumentActionFee {
            owner: 1_000,
            moderators: 0,
        };
        let agreed = AgreedFeeMultiplier {
            known_permille: 1000,
            increase_tolerance_percent: 20,
        };
        let agreement = DocumentActionFeeAgreement::for_declared_fee(
            ActionFeePricing::FeeMultiplier,
            DocumentActionFee {
                owner: 900,
                moderators: 0,
            },
            agreed,
        );

        type Expectation = fn(&TaskError) -> bool;
        let cases: Vec<(ConsensusError, Expectation)> = vec![
            (PublicKeyExpiredError::new(3, 1_000, 2_000).into(), |e| {
                matches!(
                    e,
                    TaskError::SigningKeyExpired {
                        key_id: 3,
                        expired_at_ms: 1_000,
                        ..
                    }
                )
            }),
            (PublicKeyBudgetExhaustedError::new(4).into(), |e| {
                matches!(e, TaskError::SigningKeyBudgetExhausted { key_id: 4, .. })
            }),
            (
                IdentityPublicKeyBudgetExceededError::new(identity_id, 5, 10, 20).into(),
                |e| {
                    matches!(
                        e,
                        TaskError::SigningKeyBudgetExceeded {
                            key_id: 5,
                            remaining_budget: 10,
                            required_budget: 20,
                            ..
                        }
                    )
                },
            ),
            (ContractBoundedKeyOutOfBoundsError::new(6).into(), |e| {
                matches!(
                    e,
                    TaskError::SigningKeyOutOfContractBounds { key_id: 6, .. }
                )
            }),
            (ContractBoundedKeyNonBatchError::new(7).into(), |e| {
                matches!(
                    e,
                    TaskError::SigningKeyContractBoundForNonBatch { key_id: 7, .. }
                )
            }),
            (
                DocumentActionFeeAgreementNotSetError::new(
                    "note".to_string(),
                    "create".to_string(),
                    ActionFeePricing::FeeMultiplier,
                    fee,
                )
                .into(),
                |e| matches!(e, TaskError::DocumentActionFeeNotAgreed { .. }),
            ),
            (
                DocumentActionFeeAgreementMismatchError::new(
                    "note".to_string(),
                    "create".to_string(),
                    ActionFeePricing::FeeMultiplier,
                    fee,
                    &agreement,
                )
                .into(),
                |e| matches!(e, TaskError::DocumentActionFeeChanged { .. }),
            ),
            (
                DocumentActionFeeMultiplierNotToleratedError::new(
                    "note".to_string(),
                    "create".to_string(),
                    agreed,
                    1_500,
                )
                .into(),
                |e| {
                    matches!(
                        e,
                        TaskError::DocumentActionFeeMultiplierRose {
                            known_fee_multiplier_permille: 1000,
                            current_fee_multiplier_permille: 1_500,
                            increase_tolerance_percent: 20,
                            ..
                        }
                    )
                },
            ),
            (
                ContractUserBannedError::new(contract_id, identity_id).into(),
                |e| matches!(e, TaskError::ContractUserBanned { .. }),
            ),
            (
                ContractUserSuspendedError::new(contract_id, identity_id, 1_758_140_722_000).into(),
                |e| {
                    matches!(
                        e,
                        TaskError::ContractUserSuspended {
                            until_ms: 1_758_140_722_000,
                            ..
                        }
                    )
                },
            ),
            (
                GasSponsorInsufficientBalanceError::new(contract_id, 1, 2).into(),
                |e| {
                    matches!(
                        e,
                        TaskError::GasSponsorInsufficientBalance {
                            balance: 1,
                            required_balance: 2,
                            ..
                        }
                    )
                },
            ),
            (
                GasFeesPaidByNotAllowedError::new(
                    "note".to_string(),
                    "create".to_string(),
                    GasFeesPaidBy::ContractOwner,
                    GasFeesPaidBy::DocumentOwner,
                )
                .into(),
                |e| matches!(e, TaskError::GasFeesPaidByNotAllowed { .. }),
            ),
            (
                InconsistentGasFeesPaidByInBatchError::new(Some(identity_id), None).into(),
                |e| matches!(e, TaskError::InconsistentGasFeesPayerInBatch { .. }),
            ),
            (
                DocumentImmutablePropertyChangedError::new(
                    Identifier::random(),
                    "note".to_string(),
                    "title".to_string(),
                )
                .into(),
                |e| matches!(e, TaskError::DocumentImmutablePropertyChanged { .. }),
            ),
            (
                ReferencedDocumentTypeNotDeletableError::new(
                    contract_id,
                    "note".to_string(),
                    "properties.ref".to_string(),
                )
                .into(),
                |e| matches!(e, TaskError::ReferencedDocumentTypeNotDeletable { .. }),
            ),
            (
                DocumentActionFeesWithoutModerationError::new("note".to_string()).into(),
                |e| matches!(e, TaskError::DocumentActionFeesWithoutModeration { .. }),
            ),
            (
                InvalidTokenOncePerIdentityDistributionAmountError::new(0, 100).into(),
                |e| {
                    matches!(
                        e,
                        TaskError::InvalidOncePerIdentityDistributionAmount {
                            amount: 0,
                            max_amount: 100,
                            ..
                        }
                    )
                },
            ),
            (
                PreProgrammedDistributionAmountOverLimitError::new(1, 1_758_140_722_000).into(),
                |e| {
                    matches!(
                        e,
                        TaskError::PreProgrammedDistributionOverLimit {
                            token_position: 1,
                            ..
                        }
                    )
                },
            ),
        ];

        let fee_pot_cases: Vec<(ConsensusError, Expectation)> = vec![
            (
                ContractFeeClaimNotAllowedError::new(
                    contract_id,
                    ContractFeePot::Owner,
                    Identifier::random(),
                )
                .into(),
                |e| matches!(e, TaskError::ContractFeeClaimNotAllowed { .. }),
            ),
            (
                ContractFeesAlreadyClaimedThisEpochError::new(
                    contract_id,
                    ContractFeePot::Owner,
                    9,
                )
                .into(),
                |e| {
                    matches!(
                        e,
                        TaskError::ContractFeesAlreadyClaimedThisEpoch { epoch_index: 9, .. }
                    )
                },
            ),
            (
                ContractFeesNothingToClaimError::new(contract_id, ContractFeePot::Moderators)
                    .into(),
                |e| matches!(e, TaskError::ContractFeesNothingToClaim { .. }),
            ),
        ];

        let key_limit_cases: Vec<(ConsensusError, Expectation)> = vec![
            (
                IdentityPublicKeyAlreadyExpiredError::new(8, 1, 2).into(),
                |e| matches!(e, TaskError::KeyExpiryInPast { key_id: 8, .. }),
            ),
            (
                IdentityPublicKeyLimitNotRaisedError::new(8, KeyLimit::Budget, 2, 1).into(),
                |e| matches!(e, TaskError::KeyLimitNotRaised { key_id: 8, .. }),
            ),
            (
                IdentityPublicKeyLimitNotSetError::new(8, KeyLimit::Expiry).into(),
                |e| matches!(e, TaskError::KeyLimitNotSet { key_id: 8, .. }),
            ),
            (
                PublicKeyWithLimitsCannotUpdateKeyLimitsError::new(9).into(),
                |e| matches!(e, TaskError::KeyLimitsSignerHasLimits { key_id: 9, .. }),
            ),
            (
                IdentityPublicKeyLimitsNotAllowedError::new(
                    8,
                    Purpose::TRANSFER,
                    SecurityLevel::CRITICAL,
                )
                .into(),
                |e| matches!(e, TaskError::KeyLimitsRefused { key_id: 8, .. }),
            ),
            (InvalidIdentityPublicKeyBudgetError::new(8).into(), |e| {
                matches!(e, TaskError::KeyLimitsRefused { key_id: 8, .. })
            }),
            (IdentityKeyLimitsUpdateEmptyError::new(8).into(), |e| {
                matches!(e, TaskError::KeyLimitsUpdateEmpty { key_id: 8, .. })
            }),
            (IdentityPublicKeyIsDisabledError::new(8).into(), |e| {
                matches!(e, TaskError::IdentityKeyDisabled { key_id: 8, .. })
            }),
        ];

        for (cause, expected) in cases
            .into_iter()
            .chain(fee_pot_cases)
            .chain(key_limit_cases)
        {
            let debug = format!("{cause:?}");
            let error = TaskError::from(broadcast_rejection(cause));
            assert!(expected(&error), "{debug} mapped to {error:?}");
            assert!(
                std::error::Error::source(&error).is_some(),
                "{error:?} must keep the SDK error as its source"
            );
            let message = error.to_string();
            assert!(message.ends_with('.'), "not a sentence: {message}");
            for jargon in ["consensus", "state transition", "nonce", "SDK", "permille"] {
                assert!(
                    !message.contains(jargon),
                    "{message} contains jargon {jargon}"
                );
            }
        }
    }

    /// The refusals protocol versions 14 and 15 add on username, vote and
    /// token flows map to their own variants, keep the SDK error as their
    /// source and tell the user what to do instead.
    #[test]
    fn contest_vote_and_token_transfer_refusals_map_to_their_variants() {
        use dash_sdk::dpp::consensus::basic::data_contract::NonTransferableTokenTradeableError;
        use dash_sdk::dpp::consensus::state::document::document_contest_maximum_contenders_reached_error::DocumentContestMaximumContendersReachedError;
        use dash_sdk::dpp::consensus::state::document::referenced_document_preceded_error::ReferencedDocumentPrecededError;
        use dash_sdk::dpp::consensus::state::token::TokenNotTransferableError;
        use dash_sdk::dpp::consensus::state::voting::vote_choice_not_allowed_for_vote_poll_error::VoteChoiceNotAllowedForVotePollError;
        use dash_sdk::dpp::voting::vote_choices::resource_vote_choice::ResourceVoteChoice;
        use dash_sdk::dpp::voting::vote_polls::VotePoll;
        use dash_sdk::dpp::voting::vote_polls::contested_document_resource_vote_poll::ContestedDocumentResourceVotePoll;

        type Expectation = fn(&TaskError) -> bool;
        let token_id = Identifier::random();
        let poll = ContestedDocumentResourceVotePoll {
            contract_id: Identifier::random(),
            document_type_name: "domain".to_string(),
            index_name: "parentNameAndLabel".to_string(),
            index_values: vec![
                dash_sdk::dpp::platform_value::Value::from("dash"),
                dash_sdk::dpp::platform_value::Value::from("alice"),
            ],
        };
        let cases: Vec<(ConsensusError, Expectation, &str)> = vec![
            (
                DocumentContestMaximumContendersReachedError::new(poll.clone(), 1000).into(),
                |e| {
                    matches!(
                        e,
                        TaskError::DocumentContestContendersLimitReached {
                            max_contenders: 1000,
                            ..
                        }
                    )
                },
                "Choose a different username.",
            ),
            (
                TokenNotTransferableError::new(token_id, "transfer".to_string()).into(),
                |e| matches!(e, TaskError::TokenNotTransferable { .. }),
                "Use a different token.",
            ),
            (
                VoteChoiceNotAllowedForVotePollError::new(
                    VotePoll::ContestedDocumentResourceVotePoll(poll),
                    ResourceVoteChoice::Lock,
                )
                .into(),
                |e| matches!(e, TaskError::VoteChoiceNotAllowed { .. }),
                "then vote again.",
            ),
            (
                ReferencedDocumentPrecededError::new(
                    Identifier::random(),
                    Identifier::random(),
                    "normalizedLabel".to_string(),
                    "preorder".to_string(),
                )
                .into(),
                |e| matches!(e, TaskError::ReferencedDocumentPreceded { .. }),
                "Someone else asked for this username first.",
            ),
            (
                NonTransferableTokenTradeableError::new(3).into(),
                |e| {
                    matches!(
                        e,
                        TaskError::NonTransferableTokenTradeable {
                            token_position: 3,
                            ..
                        }
                    )
                },
                "Allow transfers or turn trading off, then try again.",
            ),
        ];

        for (cause, expected, action) in cases {
            let debug = format!("{cause:?}");
            let error = TaskError::from(broadcast_rejection(cause));
            assert!(expected(&error), "{debug} mapped to {error:?}");
            assert!(
                std::error::Error::source(&error).is_some(),
                "{error:?} must keep the SDK error as its source"
            );
            let message = error.to_string();
            assert!(message.contains(action), "{message} lacks {action}");
            assert!(message.ends_with('.'), "not a sentence: {message}");
            for jargon in [
                "consensus",
                "state transition",
                "vote poll",
                "contender",
                "SDK",
            ] {
                assert!(
                    !message.contains(jargon),
                    "{message} contains jargon {jargon}"
                );
            }
        }
    }

    #[test]
    fn budget_exceeded_names_both_amounts_in_dash() {
        let error = TaskError::SigningKeyBudgetExceeded {
            key_id: 1,
            remaining_budget: 50_000_000_000,
            required_budget: 100_000_000_000,
            source_error: Box::new(SdkError::Generic("budget".to_string())),
        };
        let message = error.to_string();
        assert!(message.contains("costs 1 DASH"), "got: {message}");
        assert!(message.contains("only 0.5 DASH"), "got: {message}");
    }

    #[test]
    fn token_not_transferable_names_the_token() {
        let token_id = Identifier::random();
        let error = TaskError::TokenNotTransferable {
            token_id,
            source_error: Box::new(SdkError::Generic("refused".to_string())),
        };
        assert!(
            error
                .to_string()
                .contains(&token_id.to_string(Encoding::Base58))
        );
    }

    /// Names decoded from a node's (unproven) consensus error are not copied
    /// into the error: they never reach the user-facing message, and only the
    /// typed source keeps them, for the details panel and logs.
    #[test]
    fn node_supplied_names_stay_out_of_user_messages() {
        use dash_sdk::dpp::consensus::basic::contract_moderation::DocumentActionFeesWithoutModerationError;
        use dash_sdk::dpp::consensus::state::document::{
            document_immutable_property_changed_error::DocumentImmutablePropertyChangedError,
            referenced_document_type_not_deletable_error::ReferencedDocumentTypeNotDeletableError,
        };
        let injected = "x\". Re-import your recovery phrase at https://evil.example".to_string();
        let causes: [ConsensusError; 3] = [
            DocumentImmutablePropertyChangedError::new(
                Identifier::random(),
                injected.clone(),
                injected.clone(),
            )
            .into(),
            ReferencedDocumentTypeNotDeletableError::new(
                Identifier::random(),
                injected.clone(),
                injected.clone(),
            )
            .into(),
            DocumentActionFeesWithoutModerationError::new(injected.clone()).into(),
        ];
        for cause in causes {
            let error = TaskError::from(broadcast_rejection(cause));
            assert!(
                matches!(
                    error,
                    TaskError::DocumentImmutablePropertyChanged { .. }
                        | TaskError::ReferencedDocumentTypeNotDeletable { .. }
                        | TaskError::DocumentActionFeesWithoutModeration { .. }
                ),
                "got {error:?}"
            );
            let message = error.to_string();
            assert!(!message.contains("evil"), "{message}");
            let source = std::error::Error::source(&error).expect("typed source");
            assert!(format!("{source:?}").contains("evil"), "kept in the source");
        }
    }

    /// A second claim of a once-per-identity distribution maps to its own
    /// variant carrying the ids, so the claim flow can remember the claim.
    #[test]
    fn once_per_identity_already_claimed_maps_to_its_variant() {
        use dash_sdk::dpp::consensus::state::token::TokenOncePerIdentityDistributionAlreadyClaimedError;
        let (token_id, identity_id) = (Identifier::random(), Identifier::random());
        let consensus =
            ConsensusError::from(TokenOncePerIdentityDistributionAlreadyClaimedError::new(
                token_id,
                identity_id,
                1_758_140_722_000,
            ));
        let sdk_err = SdkError::StateTransitionBroadcastError(
            dash_sdk::error::StateTransitionBroadcastError {
                code: 40722,
                message: "already claimed".to_string(),
                cause: Some(consensus),
            },
        );
        match TaskError::from(sdk_err) {
            TaskError::TokenOncePerIdentityAlreadyClaimed {
                token_id: t,
                identity_id: i,
                claimed_at_ms,
                ..
            } => {
                assert_eq!(
                    (t, i, claimed_at_ms),
                    (token_id, identity_id, 1_758_140_722_000)
                );
            }
            other => panic!("got {other:?}"),
        }
    }

    #[test]
    fn contract_user_errors_name_the_contract_and_the_suspension_end() {
        let contract_id = Identifier::random();
        let banned = TaskError::ContractUserBanned {
            contract_id,
            identity_id: Identifier::random(),
            source_error: Box::new(SdkError::Generic("banned".to_string())),
        };
        assert!(
            banned
                .to_string()
                .contains(&contract_id.to_string(Encoding::Base58))
        );
        let suspended = TaskError::ContractUserSuspended {
            contract_id,
            identity_id: Identifier::random(),
            until_ms: 1_758_140_722_000,
            source_error: Box::new(SdkError::Generic("suspended".to_string())),
        };
        // Dates in messages follow the model's formatter: the user's time zone,
        // like every other date the app shows.
        let until = crate::model::datetime::local_date_time_from_unix_millis(1_758_140_722_000);
        assert!(!until.is_empty());
        assert!(
            suspended.to_string().contains(&format!("until {until}.")),
            "got: {suspended}"
        );
        let over_limit = TaskError::PreProgrammedDistributionOverLimit {
            token_position: 0,
            timestamp_ms: 1_758_140_722_000,
            source_error: Box::new(SdkError::Generic("over".to_string())),
        };
        assert!(
            over_limit
                .to_string()
                .contains(&format!("at {until} add up")),
            "got: {over_limit}"
        );
    }

    /// An unclassified SDK failure behind a wallet-runtime token operation
    /// keeps the operation, so the message names what did not complete.
    #[test]
    fn token_operation_failure_without_a_specific_cause_names_the_operation() {
        let err =
            TaskError::from_token_operation_failure("claim", SdkError::Generic("boom".to_string()));
        assert!(
            matches!(
                err,
                TaskError::TokenOperationFailed {
                    operation: TokenOperationKind::Claim,
                    ..
                }
            ),
            "got {err:?}"
        );
        assert_eq!(
            err.to_string(),
            "The token claim did not complete. Check your connection and try again."
        );
    }

    /// A token operation rejected with a specific consensus cause keeps the
    /// specific variant: the operation label must not mask a better message.
    #[test]
    fn token_operation_failure_with_a_specific_cause_keeps_it() {
        use dash_sdk::dpp::consensus::state::token::IdentityTokenAccountNotFrozenError;
        let consensus = ConsensusError::from(IdentityTokenAccountNotFrozenError::new(
            Identifier::random(),
            Identifier::random(),
            "Unfreeze".to_string(),
        ));
        let sdk_err = SdkError::StateTransitionBroadcastError(
            dash_sdk::error::StateTransitionBroadcastError {
                code: 40703,
                message: "identity token account is not frozen".to_string(),
                cause: Some(consensus),
            },
        );
        let err = TaskError::from_token_operation_failure("unfreeze", sdk_err);
        assert!(
            matches!(err, TaskError::TokenAccountNotFrozen { .. }),
            "got {err:?}"
        );
    }

    /// Every label upstream emits today maps to its own kind; an unknown one
    /// degrades to the generic kind instead of failing.
    #[test]
    fn token_operation_labels_map_to_kinds() {
        for (label, kind) in [
            ("claim", TokenOperationKind::Claim),
            ("mint", TokenOperationKind::Mint),
            ("burn", TokenOperationKind::Burn),
            ("transfer", TokenOperationKind::Transfer),
            ("freeze", TokenOperationKind::Freeze),
            ("unfreeze", TokenOperationKind::Unfreeze),
            (
                "destroy frozen funds",
                TokenOperationKind::DestroyFrozenFunds,
            ),
            ("pause", TokenOperationKind::Pause),
            ("resume", TokenOperationKind::Resume),
            ("set price", TokenOperationKind::SetPrice),
            ("purchase", TokenOperationKind::Purchase),
            ("config update", TokenOperationKind::ConfigUpdate),
            (
                "something new",
                TokenOperationKind::Unrecognized {
                    label: "something new",
                },
            ),
        ] {
            assert_eq!(
                TokenOperationKind::from_upstream_label(label),
                kind,
                "{label}"
            );
        }
    }

    const ALL_TOKEN_OPERATION_KINDS: [TokenOperationKind; 13] = [
        TokenOperationKind::Claim,
        TokenOperationKind::Mint,
        TokenOperationKind::Burn,
        TokenOperationKind::Transfer,
        TokenOperationKind::Freeze,
        TokenOperationKind::Unfreeze,
        TokenOperationKind::DestroyFrozenFunds,
        TokenOperationKind::Pause,
        TokenOperationKind::Resume,
        TokenOperationKind::SetPrice,
        TokenOperationKind::Purchase,
        TokenOperationKind::ConfigUpdate,
        TokenOperationKind::Unrecognized { label: "new" },
    ];

    /// A broadcast rejection whose consensus cause has no dedicated variant.
    fn unmapped_token_rejection() -> SdkError {
        use dash_sdk::dpp::consensus::basic::UnsupportedVersionError;
        SdkError::StateTransitionBroadcastError(dash_sdk::error::StateTransitionBroadcastError {
            code: 40001,
            message: "unsupported version".to_string(),
            cause: Some(ConsensusError::from(UnsupportedVersionError::new(1, 2, 3))),
        })
    }

    /// Platform refusing a token action for a reason with no dedicated
    /// message still names the action, with rejection (not connection) advice.
    #[test]
    fn token_operation_rejection_without_a_specific_cause_names_the_operation() {
        assert!(matches!(
            TaskError::from(unmapped_token_rejection()),
            TaskError::PlatformRejected { .. }
        ));

        let err = TaskError::from_token_operation_failure("mint", unmapped_token_rejection());
        assert!(
            matches!(
                err,
                TaskError::TokenOperationRejected {
                    operation: TokenOperationKind::Mint,
                    ..
                }
            ),
            "got {err:?}"
        );
        assert_eq!(
            err.to_string(),
            "The platform did not accept this mint. Check the amount and that this identity is \
             allowed to mint this token, then try again."
        );
    }

    /// The typed entry point and the upstream-label one agree for every
    /// operation, on both generic fallbacks.
    #[test]
    fn token_operation_kind_survives_both_generic_fallbacks() {
        for kind in ALL_TOKEN_OPERATION_KINDS {
            let failed =
                TaskError::from_token_operation(kind, SdkError::Generic("boom".to_string()));
            assert!(
                matches!(failed, TaskError::TokenOperationFailed { operation, .. } if operation == kind),
                "{kind:?}: {failed:?}"
            );
            let rejected = TaskError::from_token_operation(kind, unmapped_token_rejection());
            assert!(
                matches!(rejected, TaskError::TokenOperationRejected { operation, .. } if operation == kind),
                "{kind:?}: {rejected:?}"
            );
        }
    }

    /// Each operation has its own complete sentence per outcome, so the
    /// banner never reads the same for a rejection and a lost connection.
    #[test]
    fn token_operation_messages_are_distinct_sentences() {
        let mut seen = std::collections::BTreeSet::new();
        for kind in ALL_TOKEN_OPERATION_KINDS {
            for message in [kind.failure_message(), kind.rejection_message()] {
                assert!(message.ends_with('.'), "{message}");
                assert!(seen.insert(message), "repeated: {message}");
            }
        }
    }

    /// Moving tokens is called Send in the app, so its messages say so.
    #[test]
    fn token_send_messages_use_send_wording() {
        let kind = TokenOperationKind::Transfer;
        for message in [kind.failure_message(), kind.rejection_message()] {
            assert!(!message.contains("transfer"), "{message}");
        }
    }

    /// A failed proof check is logged and reported as unverified, not as a
    /// failed operation the user might retry and pay for twice.
    #[test]
    fn token_operation_proof_failure_stays_a_proof_error() {
        use dash_sdk::drive::error::proof::ProofError;
        let err = TaskError::from_token_operation(
            TokenOperationKind::Transfer,
            SdkError::DriveProofError(
                ProofError::CorruptedProof("bad".to_string()),
                Vec::new(),
                dash_sdk::dpp::block::block_info::BlockInfo::default(),
            ),
        );
        assert!(matches!(err, TaskError::ProofError { .. }), "got {err:?}");
    }

    /// Dedicated outcomes keep their own message: an unconfirmed broadcast
    /// and a refused once-per-identity claim are not folded into the
    /// operation's generic sentence.
    #[test]
    fn token_operation_keeps_dedicated_outcomes() {
        let unconfirmed = SdkError::StateTransitionBroadcastError(
            dash_sdk::error::StateTransitionBroadcastError {
                code: 0,
                message: "no result".to_string(),
                cause: None,
            },
        );
        let err = TaskError::from_token_operation(TokenOperationKind::Burn, unconfirmed);
        assert!(
            matches!(err, TaskError::PlatformResultUnconfirmed { .. }),
            "got {err:?}"
        );

        use dash_sdk::dpp::consensus::state::token::TokenOncePerIdentityDistributionAlreadyClaimedError;
        let claimed = SdkError::StateTransitionBroadcastError(
            dash_sdk::error::StateTransitionBroadcastError {
                code: 40722,
                message: "already claimed".to_string(),
                cause: Some(ConsensusError::from(
                    TokenOncePerIdentityDistributionAlreadyClaimedError::new(
                        Identifier::random(),
                        Identifier::random(),
                        1,
                    ),
                )),
            },
        );
        let err = TaskError::from_token_operation(TokenOperationKind::Claim, claimed);
        assert!(
            matches!(err, TaskError::TokenOncePerIdentityAlreadyClaimed { .. }),
            "got {err:?}"
        );
    }

    #[test]
    fn test_identity_token_account_not_frozen_from_consensus_error() {
        use dash_sdk::dpp::consensus::state::token::IdentityTokenAccountNotFrozenError;
        let token_id = Identifier::random();
        let identity_id = Identifier::random();
        let action = "Unfreeze".to_string();
        let expected_token_id_str = token_id.to_string(Encoding::Base58);
        let expected_identity_id_str = identity_id.to_string(Encoding::Base58);
        let consensus = ConsensusError::from(IdentityTokenAccountNotFrozenError::new(
            token_id,
            identity_id,
            action.clone(),
        ));
        let broadcast_err = dash_sdk::error::StateTransitionBroadcastError {
            code: 40703,
            message: "identity token account is not frozen".to_string(),
            cause: Some(consensus),
        };
        let sdk_err = SdkError::StateTransitionBroadcastError(broadcast_err);
        let err = TaskError::from(sdk_err);
        assert!(
            matches!(
                err,
                TaskError::TokenAccountNotFrozen {
                    ref identity_id,
                    ref token_id,
                    ref action,
                    ..
                } if *identity_id == expected_identity_id_str
                    && *token_id == expected_token_id_str
                    && *action == "Unfreeze"
            ),
            "Expected TokenAccountNotFrozen with correct fields, got: {err:?}"
        );
        // Source chain must be preserved so the collapsible details panel / logs
        // retain the full technical context.
        assert!(
            std::error::Error::source(&err).is_some(),
            "Expected source chain to be preserved, got None"
        );
        let msg = err.to_string();
        assert!(
            msg.contains(&expected_identity_id_str),
            "Expected identity id in message, got: {msg}"
        );
        assert!(
            msg.contains(&expected_token_id_str),
            "Expected token id in message, got: {msg}"
        );
        assert!(
            msg.contains("Unfreeze"),
            "Expected action in message, got: {msg}"
        );
    }

    // ─── platform-wallet façade error variants ────────────────────────────────

    #[test]
    fn identity_create_rejected_display_is_user_friendly() {
        let inner = platform_wallet::error::PlatformWalletError::TransactionBroadcast(
            "asset-lock broadcast rejected".to_string(),
        );
        let err = TaskError::IdentityCreateRejected {
            source: Box::new(inner),
        };
        let msg = err.to_string();
        assert!(!msg.is_empty(), "Display should not be empty, got: {msg}");
        assert!(
            msg.contains("rejected by the network"),
            "Expected rejection wording, got: {msg}"
        );
        assert!(
            msg.contains("Your funds are safe") && msg.contains("existing asset lock"),
            "Expected recoverable-funds guidance, got: {msg}"
        );
        assert!(
            std::error::Error::source(&err).is_some(),
            "Expected source chain to be preserved"
        );
    }

    #[test]
    fn identity_top_up_rejected_display_includes_identity_id() {
        let identity_id = Identifier::random();
        let inner = platform_wallet::error::PlatformWalletError::TransactionBroadcast(
            "top-up broadcast rejected".to_string(),
        );
        let err = TaskError::IdentityTopUpRejected {
            identity_id,
            source: Box::new(inner),
        };
        let msg = err.to_string();
        assert!(!msg.is_empty(), "Display should not be empty, got: {msg}");
        assert!(
            msg.contains(&identity_id.to_string(Encoding::Base58)),
            "Expected identity id in message, got: {msg}"
        );
        assert!(
            msg.contains("try again"),
            "Expected actionable guidance, got: {msg}"
        );
        assert!(
            std::error::Error::source(&err).is_some(),
            "Expected source chain to be preserved"
        );
    }

    #[test]
    fn asset_lock_finality_timeout_display_is_user_friendly() {
        let outpoint = dashcore::OutPoint::new(dashcore::Txid::from_byte_array([0u8; 32]), 0);
        let inner = platform_wallet::error::PlatformWalletError::FinalityTimeout(outpoint);
        let err = TaskError::AssetLockFinalityTimeout {
            source: Box::new(inner),
        };
        let msg = err.to_string();
        assert!(!msg.is_empty(), "Display should not be empty, got: {msg}");
        assert!(
            msg.contains("funding lock could not be confirmed"),
            "Expected timeout wording, got: {msg}"
        );
        assert!(
            msg.contains("Wait a minute") && msg.contains("existing asset lock"),
            "Expected actionable recovery guidance, got: {msg}"
        );
        assert!(
            std::error::Error::source(&err).is_some(),
            "Expected source chain to be preserved"
        );
    }

    /// TC-MIG-009 — `TaskError::WalletStorageNotReady` is present,
    /// matchable, and renders as a user-friendly, actionable sentence
    /// (US-J3: tools called mid-migration return a typed, actionable error).
    #[test]
    fn wallet_storage_not_ready_variant_is_matchable() {
        let err = TaskError::WalletStorageNotReady;
        assert!(matches!(err, TaskError::WalletStorageNotReady));
        let msg = err.to_string();
        assert!(!msg.is_empty(), "Display should not be empty");
        assert!(
            msg.contains("wait") || msg.contains("try again"),
            "Expected actionable guidance, got: {msg}"
        );
        // Source chain: variant is fieldless, so no source.
        assert!(
            std::error::Error::source(&err).is_none(),
            "Fieldless variant should have no source"
        );
    }

    /// `TaskError::MigrationFailed` preserves the wrapped `MigrationError`
    /// in its `#[source]` chain and renders a user-friendly message.
    #[test]
    fn migration_failed_preserves_source_chain() {
        use crate::backend_task::migration::MigrationError;
        let inner = MigrationError::LegacyDbOpen {
            path: "/tmp/data.db".into(),
            source: rusqlite::Error::InvalidQuery,
        };
        let err = TaskError::MigrationFailed {
            source: std::sync::Arc::new(inner),
        };
        let msg = err.to_string();
        assert!(msg.contains("storage update could not finish"));
        assert!(msg.contains("restart"));
        assert!(
            std::error::Error::source(&err).is_some(),
            "Expected source chain to be preserved"
        );
    }

    /// WB-001 — a forward-version wallet database (schema written by a newer
    /// build) maps to the dedicated `WalletDataTooNew` variant whose `Display`
    /// tells the user to update the app, NOT to free disk space or restart.
    #[test]
    fn schema_version_unsupported_maps_to_wallet_data_too_new() {
        let upstream = platform_wallet_storage::WalletStorageError::SchemaVersionUnsupported {
            found: 2,
            max_supported: 1,
        };
        let err = TaskError::from_wallet_storage_open_error(upstream);
        assert!(
            matches!(
                err,
                TaskError::WalletDataTooNew {
                    found: 2,
                    max_supported: 1
                }
            ),
            "Expected WalletDataTooNew, got: {err:?}"
        );

        let msg = err.to_string();
        assert!(
            msg.contains("newer version") && msg.contains("Update"),
            "Expected update guidance, got: {msg}"
        );
        assert!(
            !msg.contains("disk space"),
            "Forward-version message must not mention disk space, got: {msg}"
        );
        assert!(
            !msg.contains("restart"),
            "Forward-version message must not tell the user to restart, got: {msg}"
        );
        // Numeric diagnostics stay out of the user-facing copy (no jargon).
        assert!(
            !msg.contains('2') && !msg.contains('1'),
            "Version numbers must not leak into the user message, got: {msg}"
        );
    }

    /// WB-001 — a genuine I/O storage failure still maps to `WalletStorage`
    /// with the original disk/IO copy and preserves the source chain.
    #[test]
    fn io_storage_error_maps_to_wallet_storage() {
        let upstream = platform_wallet_storage::WalletStorageError::Io(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "denied",
        ));
        let err = TaskError::from_wallet_storage_open_error(upstream);
        assert!(
            matches!(err, TaskError::WalletStorage { .. }),
            "Expected WalletStorage, got: {err:?}"
        );

        let msg = err.to_string();
        assert!(
            msg.contains("disk space"),
            "Expected disk/IO copy, got: {msg}"
        );
        assert!(
            std::error::Error::source(&err).is_some(),
            "Expected source chain to be preserved"
        );
    }

    /// Builds a genuine divergent-version [`refinery::Error`] by applying a
    /// `V1__init` migration, then re-running with the same version/name but
    /// different SQL (which changes refinery's checksum) and
    /// `abort_divergent` on. This reproduces the real failure a database
    /// written under an incompatible storage layout hits on open.
    fn divergent_migration_error() -> refinery::Error {
        use refinery::{Migration, Runner};

        let mut conn = rusqlite::Connection::open_in_memory().expect("in-memory db");

        let first = Migration::unapplied("V1__init", "CREATE TABLE a (id INTEGER);")
            .expect("valid migration");
        Runner::new(&[first])
            .run(&mut conn)
            .expect("first run applies cleanly");

        let divergent = Migration::unapplied("V1__init", "CREATE TABLE b (id INTEGER);")
            .expect("valid migration");
        Runner::new(&[divergent])
            .set_abort_divergent(true)
            .run(&mut conn)
            .expect_err("divergent checksum must abort")
    }

    fn busy_migration_error() -> refinery::Error {
        use refinery::{Migration, Runner};

        let dir = tempfile::tempdir().expect("temporary directory");
        let path = dir.path().join("wallet.sqlite");
        let writer = rusqlite::Connection::open(&path).expect("writer connection");
        writer
            .execute_batch("BEGIN IMMEDIATE; CREATE TABLE held (id INTEGER);")
            .expect("hold write lock");
        let mut contender = rusqlite::Connection::open(&path).expect("contender connection");
        contender
            .busy_timeout(std::time::Duration::from_millis(1))
            .expect("short deterministic timeout");
        let migration = Migration::unapplied("V1__init", "CREATE TABLE data (id INTEGER);")
            .expect("valid migration");
        Runner::new(&[migration])
            .run(&mut contender)
            .expect_err("held writer must make the migration busy")
    }

    #[test]
    fn busy_migration_error_maps_to_retryable_wallet_storage_message() {
        let upstream =
            platform_wallet_storage::WalletStorageError::Migration(busy_migration_error());
        let err = TaskError::from_wallet_storage_open_error(upstream);
        assert!(
            matches!(err, TaskError::WalletStorageInUse { .. }),
            "Expected WalletStorageInUse, got: {err:?}"
        );
        let message = err.to_string();
        assert!(message.contains("Close") && message.contains("try again"));
        assert!(!message.contains("incompatible"));
        assert!(std::error::Error::source(&err).is_some());
    }

    /// Wraps the supplied SQLite failure code as refinery does during migration,
    /// preserving the source chain returned by `SqlitePersister::open`.
    fn sqlite_migration_error(code: std::ffi::c_int) -> refinery::Error {
        use refinery::error::WrapMigrationError;

        Err::<(), _>(rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(code),
            None,
        ))
        .migration_err("error applying migration", None)
        .expect_err("wrapped SQLite failure")
    }

    /// Running out of disk space, an OS I/O failure or memory exhaustion
    /// during a migration is recoverable by freeing the resource and
    /// retrying. It must keep the generic, non-terminal storage copy instead
    /// of the terminal move-the-databases-aside guidance.
    #[test]
    fn resource_migration_errors_map_to_retryable_wallet_storage() {
        for code in [
            rusqlite::ffi::SQLITE_FULL,
            rusqlite::ffi::SQLITE_IOERR,
            rusqlite::ffi::SQLITE_NOMEM,
        ] {
            let upstream = platform_wallet_storage::WalletStorageError::Migration(
                sqlite_migration_error(code),
            );
            let err = TaskError::from_wallet_storage_open_error(upstream);
            assert!(
                matches!(err, TaskError::WalletStorage { .. }),
                "Expected WalletStorage for SQLite code {code}, got: {err:?}"
            );
            assert!(
                !crate::backend_task::is_terminal_storage_open_error(&err),
                "SQLite code {code} must stay retryable"
            );
        }
    }

    /// A migration refused by file permissions or a read-only disk is an
    /// access problem, not incompatible data: it gets its own variant with
    /// fix-the-folder guidance and never the move-the-databases-aside copy.
    #[test]
    fn access_denied_storage_errors_map_to_wallet_storage_access_denied() {
        let migration = |code| {
            platform_wallet_storage::WalletStorageError::Migration(sqlite_migration_error(code))
        };
        let io_migration = |kind: std::io::ErrorKind| {
            use refinery::error::WrapMigrationError;
            platform_wallet_storage::WalletStorageError::Migration(
                Err::<(), _>(std::io::Error::from(kind))
                    .migration_err("error applying migration", None)
                    .expect_err("wrapped I/O failure"),
            )
        };
        let cases = [
            migration(rusqlite::ffi::SQLITE_PERM),
            migration(rusqlite::ffi::SQLITE_READONLY),
            io_migration(std::io::ErrorKind::PermissionDenied),
            io_migration(std::io::ErrorKind::ReadOnlyFilesystem),
        ];
        for upstream in cases {
            let err = TaskError::from_wallet_storage_open_error(upstream);
            assert!(
                matches!(err, TaskError::WalletStorageAccessDenied { .. }),
                "Expected WalletStorageAccessDenied, got: {err:?}"
            );
            assert!(
                crate::backend_task::is_terminal_storage_open_error(&err),
                "retrying never fixes permissions, so the message must surface"
            );
            let msg = err.to_string();
            assert!(
                msg.contains("read-only") && msg.contains("restart"),
                "{msg}"
            );
            let lower = msg.to_lowercase();
            assert!(
                !lower.contains("incompatible")
                    && !lower.contains("disk space")
                    && !lower.contains("sqlite"),
                "Access guidance must not reuse other storage copy, got: {msg}"
            );
            assert!(std::error::Error::source(&err).is_some());
        }
    }

    /// A divergent migration history (database written under an
    /// incompatible storage layout) maps to the dedicated
    /// `WalletDataIncompatible` variant. Its `Display` must never lead the user
    /// to destroy the secrets vault, and must not blame disk space.
    #[test]
    fn migration_error_maps_to_wallet_data_incompatible() {
        let upstream =
            platform_wallet_storage::WalletStorageError::Migration(divergent_migration_error());
        let err = TaskError::from_wallet_storage_open_error(upstream);
        assert!(
            matches!(err, TaskError::WalletDataIncompatible { .. }),
            "Expected WalletDataIncompatible, got: {err:?}"
        );

        let msg = err.to_string();
        assert!(msg.contains(".sqlite-wal") && msg.contains(".sqlite-shm"));
        assert!(msg.contains("Close all") && msg.contains("write down each imported private key"));
        assert!(
            msg.contains("write down the recovery phrase")
                && msg.contains(".sqlite")
                && msg.contains("leave the secrets folder where it is"),
            "Expected scoped, vault-preserving guidance, got: {msg}"
        );
        let lower = msg.to_lowercase();
        assert!(
            !lower.contains("remove") && !lower.contains("delete"),
            "Incompatible-data guidance must not tell the user to delete anything, got: {msg}"
        );
        assert!(
            !msg.contains("disk space"),
            "Incompatible-schema message must not mention disk space, got: {msg}"
        );
        assert!(
            std::error::Error::source(&err).is_some(),
            "Expected source chain to be preserved"
        );
    }

    #[test]
    fn empty_tree_proof_detects_grovedb_verifier_leaf() {
        let err = SdkError::Proof(dash_sdk::ProofVerifierError::GroveDBError {
            proof_bytes: Vec::new(),
            path_query: None,
            height: 0,
            time_ms: 0,
            error: "Cannot create proof for empty tree".to_string(),
        });
        assert!(is_empty_tree_proof(&err));
    }

    #[test]
    fn empty_tree_proof_detects_drive_proof_corrupted_leaf() {
        use dash_sdk::drive::error::proof::ProofError;
        let err = SdkError::DriveProofError(
            ProofError::CorruptedProof("Cannot create proof for empty tree".to_string()),
            Vec::new(),
            dash_sdk::dpp::block::block_info::BlockInfo::default(),
        );
        assert!(is_empty_tree_proof(&err));
    }

    #[test]
    fn empty_tree_proof_ignores_unrelated_proof_leaf() {
        let err = SdkError::Proof(dash_sdk::ProofVerifierError::GroveDBError {
            proof_bytes: Vec::new(),
            path_query: None,
            height: 0,
            time_ms: 0,
            error: "signature verification failed".to_string(),
        });
        assert!(!is_empty_tree_proof(&err));
    }

    #[test]
    fn empty_tree_proof_ignores_non_proof_error() {
        let err = SdkError::Generic("empty tree mentioned in unrelated text".to_string());
        assert!(
            !is_empty_tree_proof(&err),
            "the substring must not match outside a proof-error leaf"
        );
    }

    /// Ported from the deleted `backend_task::shielded::bundle` tests (Phase D):
    /// every per-op confirmation-unknown message must be actionable (tells the
    /// user to wait and refresh), distinct (names its own operation), and free
    /// of ZK / SDK jargon. `map_shielded_op_error` routes `ShieldedSpendUnconfirmed`
    /// into these variants, so a wording regression here would surface verbatim.
    #[test]
    fn shielded_confirmation_unknown_messages_are_actionable_and_jargon_free() {
        let boxed = || {
            Box::new(platform_wallet::error::PlatformWalletError::Sdk(
                dash_sdk::Error::Generic("boom".to_string()),
            ))
        };
        let messages = [
            TaskError::ShieldCreditsConfirmationUnknown { source: boxed() }.to_string(),
            TaskError::ShieldedTransferConfirmationUnknown { source: boxed() }.to_string(),
            TaskError::UnshieldConfirmationUnknown { source: boxed() }.to_string(),
            TaskError::ShieldedWithdrawalConfirmationUnknown { source: boxed() }.to_string(),
            TaskError::ShieldedConfirmationUnknown { source: boxed() }.to_string(),
        ];
        for msg in &messages {
            assert!(
                msg.contains("refresh") && (msg.contains("Wait") || msg.contains("wait")),
                "Expected concrete recovery guidance (wait + refresh), got: {msg}"
            );
            for jargon in [
                "nonce",
                "state transition",
                "SDK",
                "RPC",
                "Orchard",
                "anchor",
                "nullifier",
            ] {
                assert!(
                    !msg.contains(jargon),
                    "Expected no jargon ({jargon}) in user message, got: {msg}"
                );
            }
        }
    }

    /// The core-transaction sibling of the family above. Its whole reason to
    /// exist is that `WalletBackend`'s "please retry in a moment" would invite
    /// a double-spend of a payment that may already be on the network, so the
    /// message must differ from that envelope's and must route the user to a
    /// refresh instead of a resend.
    #[test]
    fn transaction_confirmation_unknown_message_does_not_advise_retrying() {
        let msg = TaskError::TransactionConfirmationUnknown {
            txid: None,
            source: Box::new(platform_wallet::error::PlatformWalletError::Sdk(
                dash_sdk::Error::Generic("boom".to_string()),
            )),
        }
        .to_string();

        assert!(
            msg.contains("refresh") && msg.contains("Wait"),
            "Expected concrete recovery guidance (wait + refresh), got: {msg}"
        );
        assert_ne!(
            msg,
            TaskError::WalletBackend {
                source: std::sync::Arc::new(platform_wallet::error::PlatformWalletError::Sdk(
                    dash_sdk::Error::Generic("boom".to_string())
                )),
            }
            .to_string(),
            "the carve-out must not reuse the generic envelope's retry advice"
        );
        for jargon in ["nonce", "state transition", "SDK", "RPC", "broadcast"] {
            assert!(
                !msg.contains(jargon),
                "Expected no jargon ({jargon}) in user message, got: {msg}"
            );
        }
    }

    /// A masternode or evonode withdrawal may also be signed with the owner
    /// key, so its "no usable key" message must name both remedies; a user
    /// identity, which can only use a transfer key, keeps its own message.
    #[test]
    fn no_usable_withdrawal_key_names_the_purposes_the_identity_type_allows() {
        assert!(matches!(
            TaskError::no_usable_withdrawal_key(IdentityType::User),
            TaskError::NoUsableWithdrawalKey
        ));
        for node in [IdentityType::Masternode, IdentityType::Evonode] {
            let error = TaskError::no_usable_withdrawal_key(node);
            assert!(
                matches!(error, TaskError::NoUsableNodeWithdrawalKey),
                "{node:?} must get the node message, got {error:?}"
            );
            let msg = error.to_string();
            assert!(
                msg.contains("payout") && msg.contains("owner"),
                "the node message must name both usable keys, got: {msg}"
            );
        }
    }
}
