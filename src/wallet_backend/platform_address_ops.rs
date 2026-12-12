//! Spends from Platform addresses on [`WalletBackend`]: credit transfers and
//! withdrawals to Core.
//!
//! Both go through platform-wallet's [`PlatformAddressWallet`], so
//! platform-wallet's own per-address balances (the ones its shield preflight
//! and input selection read) take the proof-attested post-spend values at
//! once, instead of waiting for the next platform-address sync. Each method
//! returns the entries platform-wallet committed, as
//! [`PlatformAddressEntry`]s, for the caller to apply to DET's model.
//!
//! Platform-wallet commits nothing, and the returned list is empty, when it
//! already holds the same or a fresher balance for an address, or when its
//! platform-address provider is not initialised. DET then keeps its previous
//! figures until the next platform-address sync or a manual Refresh.
//!
//! [`PlatformAddressWallet`]: platform_wallet::wallet::platform_addresses::PlatformAddressWallet

use crate::backend_task::error::TaskError;
use crate::model::wallet::{PlatformAddressEntry, Wallet, WalletSeedHash};
use std::collections::BTreeMap;
use std::sync::{Arc, RwLock};

use super::{
    DetPlatformSigner, IdentityOpErrorKind, PlatformPathIndex, WalletBackend,
    identity_op_error_kind,
};

use dash_sdk::dpp::address_funds::{AddressFundsFeeStrategy, PlatformAddress};
use dash_sdk::dpp::balances::credits::Credits;
use dash_sdk::dpp::dashcore::{Address, Network};
use dash_sdk::dpp::identity::core_script::CoreScript;
use platform_wallet::changeset::PlatformAddressChangeSet;
use platform_wallet::wallet::platform_addresses::InputSelection;

/// DIP-17 platform-payment account the explicit-input spends name. Upstream
/// reads the account only to auto-select inputs; DET always passes explicit
/// inputs, so the value is informational.
const PLATFORM_PAYMENT_ACCOUNT: u32 = 0;

impl WalletBackend {
    /// Read the cached P2PKH balance for `address` in the wallet's first
    /// Platform-payment account (account 0, key class 0) without refreshing.
    /// An address not listed in that account reads as zero.
    #[cfg(any(test, feature = "testing"))]
    pub async fn managed_platform_address_balance(
        &self,
        seed_hash: &WalletSeedHash,
        address: &PlatformAddress,
    ) -> Result<Credits, TaskError> {
        let wallet = self.resolve_wallet(seed_hash).await?;
        Ok(wallet
            .platform()
            .addresses_with_balances()
            .await
            .into_iter()
            .find_map(|(addr, balance)| (addr == *address).then_some(balance))
            .unwrap_or(0))
    }

    /// Generate the public addresses of every DET-owned slot `addresses`
    /// names in platform-wallet's managed pools, so upstream records the
    /// spend's balances for them. Upstream drops a proof entry whose address
    /// its pools do not hold, e.g. one DET issued beyond the gap window.
    async fn ensure_platform_address_slots(
        &self,
        wallet: &platform_wallet::PlatformWallet,
        path_index: &PlatformPathIndex,
        addresses: impl IntoIterator<Item = PlatformAddress>,
    ) -> Result<(), TaskError> {
        use dash_sdk::dpp::key_wallet::KeySource;
        use dash_sdk::dpp::key_wallet::account::account_collection::PlatformPaymentAccountKey;
        use dash_sdk::dpp::key_wallet::bip32::{ChildIndex, ChildNumber};

        let mut required = Vec::new();
        let mut account_highest = BTreeMap::<ChildIndex, u32>::new();
        for address in addresses {
            let Some(path) = path_index.path_for(&address) else {
                continue; // Foreign outputs are not this wallet's slots.
            };
            let children: Vec<_> = path.into_iter().copied().collect();
            // m/9'/coin'/17'/account'/key_class'/index; DET signs key class 0 only.
            let [
                _,
                _,
                _,
                ChildNumber::Hardened(account),
                ChildNumber::Hardened(ChildIndex::ZERO),
                ChildNumber::Normal(index),
            ] = children.as_slice()
            else {
                return Err(TaskError::WalletStateInconsistent);
            };
            let index = index.get();
            account_highest
                .entry(*account)
                .and_modify(|current| *current = (*current).max(index))
                .or_insert(index);
            required.push((address, *account, index));
        }
        if required.is_empty() {
            return Ok(());
        }

        // Only the manager lock is held, and it drops before any provider call.
        // Pool extension derives public children; no seed or balance is copied.
        let mut manager = wallet.wallet_manager().write().await;
        let (public_wallet, info) = manager
            .get_wallet_mut_and_info_mut(&wallet.wallet_id())
            .ok_or(TaskError::WalletStateInconsistent)?;
        for (account_index, highest) in account_highest {
            let key = PlatformPaymentAccountKey {
                account: account_index,
                key_class: ChildIndex::ZERO,
            };
            let xpub = public_wallet
                .accounts
                .platform_payment_accounts
                .get(&key)
                .ok_or(TaskError::WalletStateInconsistent)?
                .account_xpub;
            let account = info
                .core_wallet
                .platform_payment_managed_account_at_index_mut(account_index)
                .ok_or(TaskError::WalletStateInconsistent)?;
            platform_wallet::wallet::address_pool_restore::derive_through(
                &mut account.addresses,
                &KeySource::Public(xpub),
                highest,
            )
            .map_err(|source| TaskError::PlatformAddressPoolPreparationFailed { source })?;
        }
        for (expected, account_index, index) in required {
            let generated = info
                .core_wallet
                .platform_payment_managed_account_at_index(account_index)
                .and_then(|account| account.addresses.address_at_index(index))
                .ok_or(TaskError::WalletStateInconsistent)?;
            if PlatformAddress::try_from(generated).ok() != Some(expected) {
                return Err(TaskError::WalletStateInconsistent);
            }
        }
        Ok(())
    }

    /// Transfer credits between Platform addresses through platform-wallet's
    /// `PlatformAddressWallet::transfer`.
    ///
    /// `inputs` and `outputs` go to Platform as given, and `fee_strategy` is
    /// the indexed consensus strategy. Upstream records the proof-attested
    /// balances of the wallet's own addresses before returning; the result
    /// is what it committed (see the module docs for when it is empty).
    /// Holds the wallet lifecycle admission throughout, so Clear Database is
    /// refused while the spend runs.
    pub(crate) async fn transfer_platform_address_credits(
        &self,
        seed_hash: &WalletSeedHash,
        path_index: &PlatformPathIndex,
        inputs: BTreeMap<PlatformAddress, Credits>,
        outputs: BTreeMap<PlatformAddress, Credits>,
        fee_strategy: AddressFundsFeeStrategy,
    ) -> Result<Vec<PlatformAddressEntry>, TaskError> {
        let _admission = self.shielded_operation_admission().await;
        let resolved = self.resolve_paying_wallet(seed_hash).await?;
        let scope = Self::hd_scope(seed_hash);
        let changeset = self
            .inner
            .secret_access
            .with_secret_session(&scope, async |session| {
                let plaintext = session.plaintext();
                let seed = plaintext.expose_hd_seed().ok_or(TaskError::WalletLocked)?;
                let wallet = self
                    .resolve_or_register_wallet(seed_hash, resolved, seed)
                    .await?;
                self.ensure_platform_address_slots(
                    &wallet,
                    path_index,
                    inputs.keys().chain(outputs.keys()).copied(),
                )
                .await?;
                let signer = DetPlatformSigner::from_held(seed, self.inner.network, path_index);
                #[cfg(test)]
                if let Some(changeset) = self.record_platform_spend_test_proof(&wallet).await {
                    return Ok(changeset);
                }
                wallet
                    .platform()
                    .transfer(
                        PLATFORM_PAYMENT_ACCOUNT,
                        InputSelection::Explicit(inputs),
                        outputs,
                        fee_strategy,
                        None,
                        &signer,
                    )
                    .await
                    .map_err(map_platform_address_spend_error)
            })
            .await?;
        Ok(changeset_platform_entries(&changeset))
    }

    /// Withdraw credits from Platform addresses to a Core script through
    /// platform-wallet's `PlatformAddressWallet::withdraw` (no change output,
    /// no pooling).
    ///
    /// Missing signing paths of the inputs are repaired inside the spend's
    /// seed session first, so a protected wallet asks for its passphrase
    /// once. Returns what platform-wallet committed. Holds the wallet
    /// lifecycle admission throughout, like the transfer.
    pub(crate) async fn withdraw_platform_address_credits(
        &self,
        seed_hash: &WalletSeedHash,
        inputs: BTreeMap<PlatformAddress, Credits>,
        output_script: CoreScript,
        core_fee_per_byte: u32,
        fee_strategy: AddressFundsFeeStrategy,
    ) -> Result<Vec<PlatformAddressEntry>, TaskError> {
        let network = self.inner.network;
        let input_addresses: Vec<Address> = inputs
            .keys()
            .map(|address| {
                address
                    .to_address_with_network(network)
                    .ok_or(TaskError::PlatformAddressInputUnsupported)
            })
            .collect::<Result<_, _>>()?;
        let _admission = self.shielded_operation_admission().await;
        let resolved = self.resolve_paying_wallet(seed_hash).await?;
        let det_wallet = self.inner.wallet_context.wallet(seed_hash)?;
        let scope = Self::hd_scope(seed_hash);
        let changeset = self
            .inner
            .secret_access
            .with_secret_session(&scope, async |session| {
                let plaintext = session.plaintext();
                let seed = plaintext.expose_hd_seed().ok_or(TaskError::WalletLocked)?;
                let wallet = self
                    .resolve_or_register_wallet(seed_hash, resolved, seed)
                    .await?;
                let path_index =
                    repair_platform_signing_paths(&det_wallet, seed, network, &input_addresses)?;
                self.ensure_platform_address_slots(&wallet, &path_index, inputs.keys().copied())
                    .await?;
                let signer = DetPlatformSigner::from_held(seed, self.inner.network, &path_index);
                #[cfg(test)]
                if let Some(changeset) = self.record_platform_spend_test_proof(&wallet).await {
                    return Ok(changeset);
                }
                wallet
                    .platform()
                    .withdraw(
                        PLATFORM_PAYMENT_ACCOUNT,
                        InputSelection::Explicit(inputs),
                        output_script,
                        core_fee_per_byte,
                        fee_strategy,
                        None,
                        &signer,
                    )
                    .await
                    .map_err(map_platform_address_spend_error)
            })
            .await?;
        Ok(changeset_platform_entries(&changeset))
    }

    /// Resolve a spend's paying wallet before its seed session, so a
    /// poisoned or inconsistent wallet map refuses the spend without a
    /// passphrase prompt. `None` when platform-wallet has not registered the
    /// wallet yet: [`Self::resolve_or_register_wallet`] then registers it.
    /// Called under the lifecycle admission: a wallet a Clear Database run
    /// removed while the spend waited is not found, not registered again.
    async fn resolve_paying_wallet(
        &self,
        seed_hash: &WalletSeedHash,
    ) -> Result<Option<Arc<platform_wallet::PlatformWallet>>, TaskError> {
        if !self.inner.wallet_context.contains_hd(seed_hash) {
            return Err(TaskError::WalletNotFound);
        }
        match self.resolve_wallet(seed_hash).await {
            Ok(wallet) => Ok(Some(wallet)),
            Err(TaskError::WalletNotLoaded { .. } | TaskError::WalletLockedNotLoaded { .. }) => {
                Ok(None)
            }
            Err(error) => Err(error),
        }
    }

    /// The paying wallet's handle inside the seed session. A wallet DET holds
    /// that platform-wallet has not registered yet (a migrated protected
    /// wallet before unlock, or a fresh wallet whose registration failed or
    /// is still running) is registered now with the `seed` the spend signs
    /// with, at the genesis birth height, so its first chain scan starts from
    /// genesis. It joins a bootstrap registration already in flight; a fresh
    /// wallet's own registration running at the same time ends in
    /// `WalletAlreadyExists`, which counts as registered.
    async fn resolve_or_register_wallet(
        &self,
        seed_hash: &WalletSeedHash,
        resolved: Option<Arc<platform_wallet::PlatformWallet>>,
        seed: &[u8; 64],
    ) -> Result<Arc<platform_wallet::PlatformWallet>, TaskError> {
        if let Some(wallet) = resolved {
            return Ok(wallet);
        }
        self.ensure_upstream_registered(seed_hash, seed).await?;
        self.resolve_wallet(seed_hash).await
    }

    /// Make the next Platform-address spend skip its broadcast and record
    /// `address_infos` at `proof_height` instead, as upstream records a proof.
    #[cfg(test)]
    pub(crate) fn set_platform_spend_test_proof(
        &self,
        address_infos: dash_sdk::query_types::AddressInfos,
        proof_height: u64,
    ) {
        *self
            .inner
            .platform_spend_test_proof
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some((address_infos, proof_height));
    }

    /// Record the armed test proof in `wallet`, as upstream's transfer and
    /// withdrawal do after their broadcast. `None` when no proof is armed.
    #[cfg(test)]
    async fn record_platform_spend_test_proof(
        &self,
        wallet: &platform_wallet::PlatformWallet,
    ) -> Option<PlatformAddressChangeSet> {
        let (address_infos, proof_height) = self
            .inner
            .platform_spend_test_proof
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take()?;
        Some(
            wallet
                .platform()
                .reconcile_address_infos(&address_infos, proof_height, "test spend")
                .await,
        )
    }
}

/// Cache the Platform payment account xpub and register the derivation path
/// of each input the coordinator reported a balance for without one, so a
/// visible balance is always signable. Returns the signer's address→path index.
fn repair_platform_signing_paths(
    wallet: &RwLock<Wallet>,
    seed: &[u8; 64],
    network: Network,
    inputs: &[Address],
) -> Result<PlatformPathIndex, TaskError> {
    let mut wallet = wallet.write()?;
    wallet.ensure_platform_payment_account_xpub(seed, network);
    for address in inputs {
        wallet.reconcile_platform_address(address, network);
    }
    Ok(PlatformPathIndex::from_wallet(&wallet, network))
}

/// Convert the changeset platform-wallet committed into DET's entries.
/// Every committed entry knows its exact DIP-17 slot, so `index` is always
/// set. DET spends and shows P2PKH addresses only, so `p2pqkh_addresses` is
/// not read.
fn changeset_platform_entries(changeset: &PlatformAddressChangeSet) -> Vec<PlatformAddressEntry> {
    changeset
        .addresses
        .iter()
        .map(|entry| PlatformAddressEntry {
            hash: entry.address.to_bytes(),
            balance: entry.funds.balance,
            nonce: entry.funds.nonce,
            account: entry.account_index,
            index: Some(entry.address_index),
        })
        .collect()
}

/// Classify a `PlatformWalletError` from a Platform-address spend.
///
/// `Sdk` errors get the regular [`TaskError::from`] classification, the same
/// one these flows used when they called the SDK directly. Upstream promotes
/// a nonce rejection out of the SDK error, so it gets its own variant. The
/// rest go through the shared asset-lock refusal mapping, then the exhaustive
/// [`identity_op_error_kind`] buckets, so an unconfirmed broadcast never lands
/// in an envelope that advises a retry.
fn map_platform_address_spend_error(e: platform_wallet::error::PlatformWalletError) -> TaskError {
    use platform_wallet::error::PlatformWalletError as P;
    match e {
        P::Sdk(sdk_error) => TaskError::from(sdk_error),
        nonce @ P::AddressNonceMismatch { .. } => TaskError::PlatformAddressNonceMismatch {
            source: Box::new(nonce),
        },
        other => {
            super::payments::map_asset_lock_refusal_or(other, |other| match identity_op_error_kind(
                &other,
            ) {
                IdentityOpErrorKind::ConfirmationUnknown => {
                    TaskError::TransactionConfirmationUnknown {
                        txid: None,
                        source: Box::new(other),
                    }
                }
                IdentityOpErrorKind::Rejected
                | IdentityOpErrorKind::FinalityTimeout
                | IdentityOpErrorKind::NotManaged
                | IdentityOpErrorKind::Other => TaskError::WalletBackend {
                    source: Arc::new(other),
                },
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::AppContext;
    use crate::context::test_support::wired_test_app_context;
    use crate::model::wallet::birth_height::WalletOrigin;
    use dash_sdk::dpp::key_wallet::PlatformP2PKHAddress;
    use dash_sdk::platform::address_sync::AddressFunds;
    use dash_sdk::query_types::{AddressInfo, AddressInfos};
    use platform_wallet::changeset::PlatformAddressBalanceEntry;
    use platform_wallet::error::PlatformWalletError;

    fn broadcast_error(consensus: dash_sdk::dpp::consensus::ConsensusError) -> PlatformWalletError {
        PlatformWalletError::Sdk(dash_sdk::Error::StateTransitionBroadcastError(
            dash_sdk::error::StateTransitionBroadcastError {
                code: 40000,
                message: "rejected".to_string(),
                cause: Some(consensus),
            },
        ))
    }

    /// An SDK error keeps the classification `TaskError::from` gives it, as
    /// when these flows called the SDK directly.
    #[test]
    fn spend_error_keeps_sdk_classification() {
        use dash_sdk::dpp::consensus::basic::identity::IdentityAssetLockTransactionOutPointAlreadyConsumedError;
        let consensus = dash_sdk::dpp::consensus::ConsensusError::from(
            IdentityAssetLockTransactionOutPointAlreadyConsumedError::new(
                dash_sdk::dpp::dashcore::Txid::from_byte_array([0u8; 32]),
                0,
            ),
        );
        let mapped = map_platform_address_spend_error(broadcast_error(consensus));
        assert!(
            matches!(mapped, TaskError::AssetLockOutPointAlreadyConsumed { .. }),
            "got {mapped:?}"
        );
    }

    /// An unclassified rejection gets the generic `PlatformRejected`, as before.
    #[test]
    fn spend_error_keeps_generic_rejection() {
        use dash_sdk::dpp::consensus::basic::UnsupportedVersionError;
        let consensus =
            dash_sdk::dpp::consensus::ConsensusError::from(UnsupportedVersionError::new(1, 2, 3));
        let mapped = map_platform_address_spend_error(broadcast_error(consensus));
        assert!(
            matches!(mapped, TaskError::PlatformRejected { .. }),
            "got {mapped:?}"
        );
    }

    #[test]
    fn spend_error_maps_nonce_mismatch() {
        let mapped = map_platform_address_spend_error(PlatformWalletError::AddressNonceMismatch {
            address: PlatformAddress::P2pkh([1u8; 20]),
            provided_nonce: 3,
            expected_nonce: 4,
        });
        assert!(
            matches!(mapped, TaskError::PlatformAddressNonceMismatch { .. }),
            "got {mapped:?}"
        );
    }

    /// An unconfirmed broadcast may already be on chain, so it must not get
    /// an envelope that advises sending again.
    #[test]
    fn spend_error_maps_unconfirmed_broadcast() {
        let mapped = map_platform_address_spend_error(
            PlatformWalletError::TransactionBroadcastUnconfirmed("timeout".to_string()),
        );
        assert!(
            matches!(
                mapped,
                TaskError::TransactionConfirmationUnknown { txid: None, .. }
            ),
            "got {mapped:?}"
        );
    }

    #[test]
    fn spend_error_maps_preconditions_to_wallet_backend() {
        let mapped = map_platform_address_spend_error(PlatformWalletError::AddressOperation(
            "Transfer requires at least one output address".to_string(),
        ));
        assert!(
            matches!(mapped, TaskError::WalletBackend { .. }),
            "got {mapped:?}"
        );
    }

    /// Upstream classes a nonce rejection as possibly sent, so the message
    /// asks for a balance check before sending again instead of calling a
    /// resend safe.
    #[test]
    fn nonce_mismatch_message_is_plain_and_does_not_promise_a_safe_resend() {
        let msg = TaskError::PlatformAddressNonceMismatch {
            source: Box::new(PlatformWalletError::AddressNonceMismatch {
                address: PlatformAddress::P2pkh([1u8; 20]),
                provided_nonce: 3,
                expected_nonce: 4,
            }),
        }
        .to_string();
        for jargon in ["nonce", "SDK", "state transition", "consensus", "safe"] {
            assert!(!msg.contains(jargon), "message contains {jargon}: {msg}");
        }
        assert!(
            msg.contains("may already have been sent"),
            "message does not say the payment may have gone through: {msg}"
        );
        assert!(
            msg.contains("check your balance before"),
            "message lacks the action: {msg}"
        );
    }

    #[test]
    fn changeset_entries_carry_slot_balance_and_nonce() {
        let changeset = PlatformAddressChangeSet {
            addresses: vec![
                PlatformAddressBalanceEntry {
                    wallet_id: [9u8; 32],
                    account_index: 0,
                    address_index: 4,
                    address: PlatformP2PKHAddress::new([0xAA; 20]),
                    funds: AddressFunds {
                        nonce: 7,
                        balance: 0,
                        as_of_height: 120,
                    },
                },
                PlatformAddressBalanceEntry {
                    wallet_id: [9u8; 32],
                    account_index: 1,
                    address_index: 2,
                    address: PlatformP2PKHAddress::new([0xBB; 20]),
                    funds: AddressFunds {
                        nonce: 1,
                        balance: 55_000,
                        as_of_height: 120,
                    },
                },
            ],
            ..Default::default()
        };
        assert_eq!(
            changeset_platform_entries(&changeset),
            vec![
                PlatformAddressEntry {
                    hash: [0xAA; 20],
                    balance: 0,
                    nonce: 7,
                    account: 0,
                    index: Some(4),
                },
                PlatformAddressEntry {
                    hash: [0xBB; 20],
                    balance: 55_000,
                    nonce: 1,
                    account: 1,
                    index: Some(2),
                },
            ]
        );
    }

    /// Register a wallet with the context and the upstream manager, and
    /// reveal its first Platform address.
    async fn wallet_with_platform_address(
        ctx: &Arc<AppContext>,
        seed: [u8; 64],
    ) -> (WalletSeedHash, Arc<RwLock<Wallet>>, PlatformAddress) {
        let mut wallet =
            Wallet::new_from_seed(seed, Network::Testnet, Some("payer".to_string()), None)
                .expect("build wallet");
        let address = wallet
            .generate_platform_receive_address_with_seed(&seed, Network::Testnet)
            .expect("platform address");
        let platform_address = PlatformAddress::try_from(address).expect("p2pkh address");
        let (seed_hash, wallet_arc) = ctx
            .register_wallet(wallet, &seed, WalletOrigin::Fresh)
            .expect("register wallet with the context");
        ctx.wallet_backend()
            .expect("wired backend")
            .register_wallet_from_seed(&seed_hash, &seed, Some(0))
            .await
            .expect("register wallet with the upstream manager");
        (seed_hash, wallet_arc, platform_address)
    }

    /// A wallet DET holds, with its seed in the vault, that platform-wallet
    /// has not registered yet: a fresh wallet whose registration is still
    /// running, or a migrated protected wallet before unlock.
    /// Without a `password` the seed is an unprotected vault entry; with one,
    /// the wallet is protected, closed DET-side, and its seed sealed with it.
    async fn wallet_not_registered_upstream(
        ctx: &Arc<AppContext>,
        password: Option<&str>,
    ) -> (WalletSeedHash, PlatformPathIndex, PlatformAddress) {
        let seed = crate::test_support::keys::seed();
        let wallet_password = password.map(crate::model::secret::Secret::new);
        let mut wallet = Wallet::new_from_seed(
            seed,
            Network::Testnet,
            Some("payer".to_string()),
            wallet_password.as_ref(),
        )
        .expect("build wallet");
        let address = wallet
            .generate_platform_receive_address_with_seed(&seed, Network::Testnet)
            .expect("platform address");
        let owned = PlatformAddress::try_from(address).expect("p2pkh address");
        let path_index = PlatformPathIndex::from_wallet(&wallet, Network::Testnet);
        let seed_hash = wallet.seed_hash();
        if password.is_some() {
            wallet.wallet_seed.close();
        }
        assert_eq!(wallet.requires_password_unlock(), password.is_some());
        ctx.wallet_context()
            .insert_test_wallet(seed_hash, Arc::new(RwLock::new(wallet)));
        let backend = ctx.wallet_backend().expect("wired backend");
        match password {
            Some(password) => backend.wallet_seeds().set_protected(
                &seed_hash,
                &seed,
                &platform_wallet_storage::secrets::SecretString::new(password),
            ),
            None => backend.wallet_seeds().set_raw(&seed_hash, &seed),
        }
        .expect("seed in the vault");
        assert!(!backend.is_wallet_registered(&seed_hash), "precondition");
        (seed_hash, path_index, owned)
    }

    /// A wired context on the mock SDK whose secret prompt is `prompt`.
    async fn context_with_prompt(
        dir: &std::path::Path,
        prompt: &Arc<crate::wallet_backend::secret_prompt::test_support::TestPrompt>,
    ) -> Arc<AppContext> {
        let ctx = crate::context::test_support::test_app_context(dir);
        ctx.sdk.store(Arc::new(dash_sdk::Sdk::new_mock()));
        ctx.install_secret_prompt(Arc::clone(prompt) as _);
        crate::context::test_support::wire_wallet_backend(ctx).await
    }

    fn assert_spend_registered_the_wallet<T: std::fmt::Debug>(
        backend: &WalletBackend,
        seed_hash: &WalletSeedHash,
        result: Result<T, TaskError>,
    ) {
        assert!(
            !matches!(
                result,
                Err(TaskError::WalletNotLoaded { .. } | TaskError::WalletLockedNotLoaded { .. })
            ),
            "the spend must not refuse a wallet DET holds: {result:?}"
        );
        assert!(
            backend.is_wallet_registered(seed_hash),
            "the spend registers the wallet with the seed it signs with"
        );
    }

    /// The transfer task spends through platform-wallet, so a wallet DET
    /// holds that platform-wallet has not registered yet is registered with
    /// the seed the transfer signs with.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn transfer_task_from_a_wallet_not_registered_upstream_registers_it() {
        let dir = tempfile::tempdir().expect("temp dir");
        let ctx = crate::context::test_support::wired_mock_sdk_test_app_context(dir.path()).await;
        let backend = ctx.wallet_backend().expect("wired backend");
        let (seed_hash, _path_index, owned) = wallet_not_registered_upstream(&ctx, None).await;

        let result = ctx
            .transfer_platform_credits(
                seed_hash,
                BTreeMap::from([(owned, 1_000_000)]),
                BTreeMap::from([(PlatformAddress::P2pkh([0x99; 20]), 1_000_000)]),
                0,
            )
            .await;
        assert_spend_registered_the_wallet(&backend, &seed_hash, result);
    }

    /// The withdrawal task likewise.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn withdrawal_task_from_a_wallet_not_registered_upstream_registers_it() {
        let dir = tempfile::tempdir().expect("temp dir");
        let ctx = crate::context::test_support::wired_mock_sdk_test_app_context(dir.path()).await;
        let backend = ctx.wallet_backend().expect("wired backend");
        let (seed_hash, _path_index, owned) = wallet_not_registered_upstream(&ctx, None).await;

        let result = ctx
            .withdraw_from_platform_address(
                seed_hash,
                BTreeMap::from([(owned, 10_000_000)]),
                CoreScript::new_p2pkh([0x42; 20]),
                1,
                0,
            )
            .await;
        assert_spend_registered_the_wallet(&backend, &seed_hash, result);
    }

    /// A protected wallet DET holds closed (`WalletLockedNotLoaded` before the
    /// spend) is registered with the seed its session opens, behind the one
    /// passphrase prompt that session asks.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn transfer_from_a_locked_wallet_not_registered_upstream_registers_it() {
        use crate::wallet_backend::secret_prompt::test_support::{ScriptedAnswer, TestPrompt};
        let password = hex::encode(crate::test_support::keys::secret_bytes());
        let dir = tempfile::tempdir().expect("temp dir");
        let prompt = Arc::new(TestPrompt::new([ScriptedAnswer::once(&password)]));
        let ctx = context_with_prompt(dir.path(), &prompt).await;
        let backend = ctx.wallet_backend().expect("wired backend");
        let (seed_hash, path_index, owned) =
            wallet_not_registered_upstream(&ctx, Some(&password)).await;
        assert!(matches!(
            backend.resolve_wallet(&seed_hash).await,
            Err(TaskError::WalletLockedNotLoaded { .. })
        ));

        let result = backend
            .transfer_platform_address_credits(
                &seed_hash,
                &path_index,
                BTreeMap::from([(owned, 1_000_000)]),
                BTreeMap::from([(PlatformAddress::P2pkh([0x99; 20]), 1_000_000)]),
                vec![dash_sdk::dpp::address_funds::AddressFundsFeeStrategyStep::DeductFromInput(0)],
            )
            .await;
        assert_spend_registered_the_wallet(&backend, &seed_hash, result);
        assert_eq!(prompt.ask_count(), 1, "one passphrase prompt");
    }

    /// A poisoned wallet map is not an unloaded wallet: a spend from a
    /// closed protected wallet is refused before its seed session, so
    /// without a passphrase prompt and before anything is broadcast.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn transfer_refuses_a_poisoned_wallet_map_without_prompting() {
        use crate::wallet_backend::secret_prompt::test_support::TestPrompt;
        let password = hex::encode(crate::test_support::keys::secret_bytes());
        let dir = tempfile::tempdir().expect("temp dir");
        let prompt = Arc::new(TestPrompt::never());
        let ctx = context_with_prompt(dir.path(), &prompt).await;
        let backend = ctx.wallet_backend().expect("wired backend");
        let (seed_hash, path_index, owned) =
            wallet_not_registered_upstream(&ctx, Some(&password)).await;
        let poisoner = Arc::clone(&backend);
        let _ = std::thread::spawn(move || {
            let _guard = poisoner.inner.id_map.write().expect("id map");
            panic!("poison the wallet map");
        })
        .join();

        let result = backend
            .transfer_platform_address_credits(
                &seed_hash,
                &path_index,
                BTreeMap::from([(owned, 1_000_000)]),
                BTreeMap::from([(PlatformAddress::P2pkh([0x99; 20]), 1_000_000)]),
                vec![dash_sdk::dpp::address_funds::AddressFundsFeeStrategyStep::DeductFromInput(0)],
            )
            .await;
        assert!(
            matches!(result, Err(TaskError::LockPoisoned { .. })),
            "{result:?}"
        );
        assert_eq!(prompt.ask_count(), 0, "no passphrase prompt");
    }

    /// Run `spend` until it registers its wallet upstream, start Clear
    /// Database there, and check the clear is refused: otherwise the spend's
    /// registration lands after the clear and leaves a watch-only wallet behind.
    async fn assert_clear_refused_during_spend<F>(
        spend: impl FnOnce(Arc<AppContext>, WalletSeedHash, PlatformAddress) -> F,
    ) where
        F: std::future::Future<
                Output = Result<crate::backend_task::BackendTaskSuccessResult, TaskError>,
            > + Send
            + 'static,
    {
        let dir = tempfile::tempdir().expect("temp dir");
        let ctx = crate::context::test_support::wired_mock_sdk_test_app_context(dir.path()).await;
        let backend = ctx.wallet_backend().expect("wired backend");
        let (seed_hash, _path_index, owned) = wallet_not_registered_upstream(&ctx, None).await;
        backend.set_platform_spend_test_proof(AddressInfos::new(), 1);
        let pause = backend.set_registration_test_pause();

        let task = tokio::spawn(spend(Arc::clone(&ctx), seed_hash, owned));
        tokio::time::timeout(std::time::Duration::from_secs(30), pause.wait())
            .await
            .expect("the spend reaches its upstream registration");
        let clear = tokio::time::timeout(
            std::time::Duration::from_secs(30),
            ctx.clear_network_database(),
        )
        .await
        .expect("Clear Database returns");
        pause.wait().await;
        let spent = tokio::time::timeout(std::time::Duration::from_secs(30), task)
            .await
            .expect("the spend finishes")
            .expect("spend task");

        assert!(
            matches!(clear, Err(TaskError::WalletDataClearShieldedBusy { .. })),
            "Clear Database must be refused while a spend runs: {clear:?}"
        );
        spent.expect("the spend completes after the refused clear");
        assert!(
            backend.try_exclude_shielded_operations().is_ok(),
            "a finished spend releases its admission"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn clear_database_is_refused_while_a_transfer_runs() {
        assert_clear_refused_during_spend(|ctx, seed_hash, owned| async move {
            ctx.transfer_platform_credits(
                seed_hash,
                BTreeMap::from([(owned, 1_000_000)]),
                BTreeMap::from([(PlatformAddress::P2pkh([0x99; 20]), 1_000_000)]),
                0,
            )
            .await
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn clear_database_is_refused_while_a_withdrawal_runs() {
        assert_clear_refused_during_spend(|ctx, seed_hash, owned| async move {
            ctx.withdraw_from_platform_address(
                seed_hash,
                BTreeMap::from([(owned, 10_000_000)]),
                CoreScript::new_p2pkh([0x42; 20]),
                1,
                0,
            )
            .await
        })
        .await;
    }

    /// Start `spend` while Clear Database holds its admission, remove the
    /// wallet from DET as the clear does, then let the spend run. The seed
    /// stays in the vault, as after an incomplete clear.
    async fn spend_queued_behind_clear<F>(
        spend: impl FnOnce(Arc<WalletBackend>, WalletSeedHash, PlatformPathIndex, PlatformAddress) -> F,
    ) where
        F: std::future::Future<Output = Result<Vec<PlatformAddressEntry>, TaskError>>
            + Send
            + 'static,
    {
        let dir = tempfile::tempdir().expect("temp dir");
        let ctx = crate::context::test_support::wired_mock_sdk_test_app_context(dir.path()).await;
        let backend = ctx.wallet_backend().expect("wired backend");
        let (seed_hash, path_index, owned) = wallet_not_registered_upstream(&ctx, None).await;
        backend.set_platform_spend_test_proof(AddressInfos::new(), 1);

        let clear = backend
            .try_exclude_shielded_operations()
            .expect("clear admitted");
        let requests_before = backend.shielded_admission_requests();
        let task = tokio::spawn(spend(Arc::clone(&backend), seed_hash, path_index, owned));
        tokio::time::timeout(std::time::Duration::from_secs(30), async {
            while backend.shielded_admission_requests() == requests_before {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the spend reaches lifecycle admission before wallet removal");
        ctx.wallet_context()
            .remove_wallet(&seed_hash)
            .expect("the clear removes the wallet");
        drop(clear);
        let result = tokio::time::timeout(std::time::Duration::from_secs(30), task)
            .await
            .expect("the spend finishes")
            .expect("spend task");

        assert!(
            matches!(result, Err(TaskError::WalletNotFound)),
            "a spend behind Clear Database must find its wallet gone: {result:?}"
        );
        assert!(
            !backend.is_wallet_registered(&seed_hash),
            "the cleared wallet must not be registered again"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn transfer_queued_behind_clear_database_finds_the_wallet_gone() {
        spend_queued_behind_clear(|backend, seed_hash, path_index, owned| async move {
            backend
                .transfer_platform_address_credits(
                    &seed_hash,
                    &path_index,
                    BTreeMap::from([(owned, 1_000_000)]),
                    BTreeMap::from([(PlatformAddress::P2pkh([0x99; 20]), 1_000_000)]),
                    vec![
                        dash_sdk::dpp::address_funds::AddressFundsFeeStrategyStep::DeductFromInput(
                            0,
                        ),
                    ],
                )
                .await
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn withdrawal_queued_behind_clear_database_finds_the_wallet_gone() {
        spend_queued_behind_clear(|backend, seed_hash, _path_index, owned| async move {
            backend
                .withdraw_platform_address_credits(
                    &seed_hash,
                    BTreeMap::from([(owned, 10_000_000)]),
                    CoreScript::new_p2pkh([0x42; 20]),
                    1,
                    vec![
                        dash_sdk::dpp::address_funds::AddressFundsFeeStrategyStep::DeductFromInput(
                            0,
                        ),
                    ],
                )
                .await
        })
        .await;
    }

    fn infos(entries: &[(PlatformAddress, Credits, u32)]) -> AddressInfos {
        let mut infos = AddressInfos::new();
        for &(address, balance, nonce) in entries {
            infos.insert(
                address,
                Some(AddressInfo {
                    address,
                    balance,
                    nonce,
                }),
            );
        }
        infos
    }

    /// Record a spend proof the way `PlatformAddressWallet::{transfer,withdraw}`
    /// do after their broadcast, and return what platform-wallet committed.
    async fn record_spend_proof(
        wallet: &platform_wallet::PlatformWallet,
        address_infos: &AddressInfos,
        proof_height: u64,
    ) -> Vec<PlatformAddressEntry> {
        let changeset = wallet
            .platform()
            .reconcile_address_infos(address_infos, proof_height, "test spend")
            .await;
        changeset_platform_entries(&changeset)
    }

    /// A slot DET issued beyond platform-wallet's gap window is generated in
    /// its pool before the spend, so the spend's debit is recorded there and
    /// reaches DET's model.
    #[tokio::test]
    async fn issued_address_beyond_the_gap_pool_is_reconciled_after_a_spend() {
        let dir = tempfile::tempdir().expect("temp dir");
        let ctx = wired_test_app_context(dir.path()).await;
        let backend = ctx.wallet_backend().expect("backend");
        let seed = crate::test_support::keys::seed();
        let (seed_hash, wallet_arc, _) = wallet_with_platform_address(&ctx, seed).await;
        let (owned, path_index) = {
            let mut wallet = wallet_arc.write().expect("wallet");
            let mut last = None;
            for _ in 1..=20 {
                last = Some(
                    wallet
                        .generate_platform_receive_address_with_seed(&seed, Network::Testnet)
                        .expect("issued address"),
                );
            }
            let owned =
                PlatformAddress::try_from(last.expect("slot 20")).expect("platform address");
            (
                owned,
                PlatformPathIndex::from_wallet(&wallet, Network::Testnet),
            )
        };
        let upstream = backend
            .resolve_wallet(&seed_hash)
            .await
            .expect("upstream wallet");
        let before = record_spend_proof(&upstream, &infos(&[(owned, 1_000_000, 1)]), 500).await;
        assert!(
            before.is_empty(),
            "slot 20 starts outside the managed gap pool"
        );
        backend
            .ensure_platform_address_slots(&upstream, &path_index, [owned])
            .await
            .expect("register issued slots");
        let entries = record_spend_proof(&upstream, &infos(&[(owned, 750_000, 2)]), 600).await;
        assert_eq!(entries.len(), 1, "the post-spend debit must be committed");
        assert_eq!(
            (entries[0].balance, entries[0].nonce, entries[0].index),
            (750_000, 2, Some(20))
        );
        assert_eq!(upstream.platform().total_credits().await, 750_000);
        ctx.apply_platform_address_push(vec![(seed_hash, entries)]);
        assert_eq!(
            wallet_arc
                .read()
                .expect("wallet")
                .get_platform_address_info(
                    &owned
                        .to_address_with_network(Network::Testnet)
                        .expect("p2pkh")
                )
                .expect("debit")
                .balance,
            750_000
        );
    }

    /// A wallet registered with DET and platform-wallet, its seed in the vault,
    /// and DET's Platform addresses at slots 0 and 20. Slot 20 lies beyond
    /// platform-wallet's initial gap pool.
    async fn spending_wallet(
        ctx: &Arc<AppContext>,
    ) -> (
        WalletSeedHash,
        Arc<RwLock<Wallet>>,
        PlatformAddress,
        PlatformAddress,
    ) {
        let seed = crate::test_support::keys::seed();
        let (seed_hash, wallet_arc, slot_0) = wallet_with_platform_address(ctx, seed).await;
        let slot_20 = {
            let mut wallet = wallet_arc.write().expect("wallet");
            let mut last = None;
            for _ in 1..=20 {
                last = Some(
                    wallet
                        .generate_platform_receive_address_with_seed(&seed, Network::Testnet)
                        .expect("issued address"),
                );
            }
            PlatformAddress::try_from(last.expect("slot 20")).expect("platform address")
        };
        let backend = ctx.wallet_backend().expect("wired backend");
        backend
            .wallet_seeds()
            .set_raw(&seed_hash, &seed)
            .expect("seed in the vault");
        (seed_hash, wallet_arc, slot_0, slot_20)
    }

    fn det_funds(wallet: &RwLock<Wallet>, address: PlatformAddress) -> Option<(Credits, u32)> {
        wallet
            .read()
            .expect("wallet")
            .get_platform_address_info(
                &address
                    .to_address_with_network(Network::Testnet)
                    .expect("p2pkh"),
            )
            .map(|info| (info.balance, info.nonce))
    }

    async fn upstream_balances(
        backend: &WalletBackend,
        seed_hash: &WalletSeedHash,
    ) -> BTreeMap<PlatformAddress, Credits> {
        backend
            .resolve_wallet(seed_hash)
            .await
            .expect("upstream wallet")
            .platform()
            .addresses_with_balances()
            .await
            .into_iter()
            .collect()
    }

    /// A completed transfer shows its proof in platform-wallet and in DET's
    /// model alike, for the paying input and for an owned output beyond
    /// platform-wallet's gap pool.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn completed_transfer_task_updates_platform_wallet_and_det_model() {
        let dir = tempfile::tempdir().expect("temp dir");
        let ctx = wired_test_app_context(dir.path()).await;
        let backend = ctx.wallet_backend().expect("wired backend");
        let (seed_hash, wallet_arc, input, output) = spending_wallet(&ctx).await;
        backend.set_platform_spend_test_proof(
            infos(&[(input, 400_000, 1), (output, 600_000, 0)]),
            700,
        );

        let result = ctx
            .transfer_platform_credits(
                seed_hash,
                BTreeMap::from([(input, 600_000)]),
                BTreeMap::from([(output, 600_000)]),
                0,
            )
            .await;
        assert!(
            matches!(
                result,
                Ok(
                    crate::backend_task::BackendTaskSuccessResult::PlatformCreditsTransferred { .. }
                )
            ),
            "{result:?}"
        );

        let upstream = upstream_balances(&backend, &seed_hash).await;
        assert_eq!(upstream.get(&input), Some(&400_000));
        assert_eq!(upstream.get(&output), Some(&600_000));
        assert_eq!(det_funds(&wallet_arc, input), Some((400_000, 1)));
        assert_eq!(det_funds(&wallet_arc, output), Some((600_000, 0)));
    }

    /// A completed withdrawal from an address beyond platform-wallet's gap
    /// pool shows the debit in platform-wallet and in DET's model alike.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn completed_withdrawal_task_updates_platform_wallet_and_det_model() {
        let dir = tempfile::tempdir().expect("temp dir");
        let ctx = wired_test_app_context(dir.path()).await;
        let backend = ctx.wallet_backend().expect("wired backend");
        let (seed_hash, wallet_arc, _, input) = spending_wallet(&ctx).await;
        let PlatformAddress::P2pkh(input_hash) = input else {
            panic!("p2pkh address expected");
        };
        ctx.apply_platform_address_push(vec![(
            seed_hash,
            vec![PlatformAddressEntry {
                hash: input_hash,
                balance: 1_000_000,
                nonce: 0,
                account: 0,
                index: Some(20),
            }],
        )]);
        backend.set_platform_spend_test_proof(infos(&[(input, 250_000, 1)]), 700);

        let result = ctx
            .withdraw_from_platform_address(
                seed_hash,
                BTreeMap::from([(input, 750_000)]),
                CoreScript::new_p2pkh([0x42; 20]),
                1,
                0,
            )
            .await;
        assert!(
            matches!(
                result,
                Ok(crate::backend_task::BackendTaskSuccessResult::PlatformAddressWithdrawal { .. })
            ),
            "{result:?}"
        );

        let upstream = upstream_balances(&backend, &seed_hash).await;
        assert_eq!(upstream.get(&input), Some(&250_000));
        assert_eq!(det_funds(&wallet_arc, input), Some((250_000, 1)));
    }

    /// A withdrawal input DET shows a balance for without its signing path
    /// (an older wallet whose account key is not cached yet) gets the path
    /// inside the spend's seed session, before the slot is prepared upstream,
    /// so the debit reaches both views.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn withdrawal_repairs_a_missing_input_signing_path() {
        let dir = tempfile::tempdir().expect("temp dir");
        let ctx = wired_test_app_context(dir.path()).await;
        let backend = ctx.wallet_backend().expect("wired backend");
        let seed = crate::test_support::keys::seed();
        let (seed_hash, wallet_arc, _) = wallet_with_platform_address(&ctx, seed).await;
        backend
            .wallet_seeds()
            .set_raw(&seed_hash, &seed)
            .expect("seed in the vault");
        let signing_path = |address: &PlatformAddress| {
            PlatformPathIndex::from_wallet(&wallet_arc.read().expect("wallet"), Network::Testnet)
                .path_for(address)
                .is_some()
        };
        // An own address at slot 39: beyond DET's known slots and
        // platform-wallet's gap pool, so only a repaired path prepares it.
        let mut twin = Wallet::new_from_seed(seed, Network::Testnet, None, None).expect("twin");
        let input = std::iter::repeat_with(|| {
            twin.generate_platform_receive_address_with_seed(&seed, Network::Testnet)
                .expect("own address")
        })
        .take(40)
        .last()
        .map(|address| PlatformAddress::try_from(address).expect("platform address"))
        .expect("slot 39");
        wallet_arc
            .write()
            .expect("wallet")
            .platform_payment_account_xpub = None;
        let PlatformAddress::P2pkh(input_hash) = input else {
            panic!("p2pkh address expected");
        };
        ctx.apply_platform_address_push(vec![(
            seed_hash,
            vec![PlatformAddressEntry {
                hash: input_hash,
                balance: 1_000_000,
                nonce: 0,
                account: 0,
                index: None,
            }],
        )]);
        assert!(!signing_path(&input), "precondition: no signing path");
        backend.set_platform_spend_test_proof(infos(&[(input, 250_000, 1)]), 700);

        let result = ctx
            .withdraw_from_platform_address(
                seed_hash,
                BTreeMap::from([(input, 750_000)]),
                CoreScript::new_p2pkh([0x42; 20]),
                1,
                0,
            )
            .await;
        assert!(result.is_ok(), "{result:?}");
        assert!(
            signing_path(&input),
            "the input's signing path is registered"
        );
        assert_eq!(det_funds(&wallet_arc, input), Some((250_000, 1)));
    }

    /// After a spend, platform-wallet holds the proof's balance for the
    /// wallet's own address and DET's model, fed from what platform-wallet
    /// committed, shows the same figure. A third-party recipient in the same
    /// proof stays out of both.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn recorded_spend_updates_platform_wallet_and_det_model_alike() {
        let dir = tempfile::tempdir().expect("temp dir");
        let ctx = wired_test_app_context(dir.path()).await;
        let backend = ctx.wallet_backend().expect("wired backend");
        let (seed_hash, wallet_arc, owned) =
            wallet_with_platform_address(&ctx, crate::test_support::keys::seed()).await;
        let foreign = PlatformAddress::P2pkh([0x99; 20]);
        let pw = backend
            .resolve_wallet(&seed_hash)
            .await
            .expect("resolve wallet");

        let entries =
            record_spend_proof(&pw, &infos(&[(owned, 41_000, 3), (foreign, 900, 1)]), 500).await;
        assert_eq!(entries.len(), 1, "only the owned address: {entries:?}");
        let PlatformAddress::P2pkh(owned_hash) = owned else {
            panic!("p2pkh address expected");
        };
        assert_eq!(entries[0].hash, owned_hash);
        assert_eq!((entries[0].balance, entries[0].nonce), (41_000, 3));

        ctx.apply_platform_address_push(vec![(seed_hash, entries)]);

        let upstream: BTreeMap<_, _> = pw
            .platform()
            .addresses_with_balances()
            .await
            .into_iter()
            .collect();
        assert_eq!(upstream.get(&owned), Some(&41_000));
        assert!(!upstream.contains_key(&foreign));

        let wallet = wallet_arc.read().expect("wallet lock");
        let det = wallet
            .platform_address_info
            .get(
                &owned
                    .to_address_with_network(Network::Testnet)
                    .expect("p2pkh"),
            )
            .expect("DET has the owned address");
        assert_eq!((det.balance, det.nonce), (41_000, 3));
        assert!(
            !wallet.platform_address_info.contains_key(
                &foreign
                    .to_address_with_network(Network::Testnet)
                    .expect("p2pkh")
            ),
            "a foreign recipient stays out of DET's model"
        );
    }

    /// When platform-wallet already holds the same or a fresher figure, it
    /// commits nothing, so DET's model is left alone until the next sync.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn spend_proof_commits_nothing_when_platform_wallet_is_not_behind() {
        let dir = tempfile::tempdir().expect("temp dir");
        let ctx = wired_test_app_context(dir.path()).await;
        let backend = ctx.wallet_backend().expect("wired backend");
        let (seed_hash, _wallet_arc, owned) =
            wallet_with_platform_address(&ctx, crate::test_support::keys::seed()).await;
        let pw = backend
            .resolve_wallet(&seed_hash)
            .await
            .expect("resolve wallet");

        let first = record_spend_proof(&pw, &infos(&[(owned, 41_000, 3)]), 500).await;
        assert_eq!(first.len(), 1, "first proof is committed: {first:?}");

        let older = record_spend_proof(&pw, &infos(&[(owned, 80_000, 2)]), 400).await;
        assert!(older.is_empty(), "older proof is skipped: {older:?}");
        assert_eq!(
            backend
                .managed_platform_address_balance(&seed_hash, &owned)
                .await
                .expect("managed balance"),
            41_000
        );
        assert_eq!(
            backend
                .managed_platform_address_balance(&seed_hash, &PlatformAddress::P2pkh([0x99; 20]))
                .await
                .expect("unfunded managed balance"),
            0
        );
    }
}
