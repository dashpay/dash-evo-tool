use crate::backend_task::BackendTaskSuccessResult;
use crate::backend_task::TaskResult;
use crate::backend_task::error::TaskError;
use crate::context::AppContext;
use crate::model::derived_identity_key::recovery_scan_bound;
use crate::model::identity_balance::BalanceProvenance;
use crate::model::identity_discovery::{
    DiscoveryIntent, DiscoveryReadiness, DiscoverySummary, IDENTITY_GAP_LIMIT,
    IDENTITY_SCAN_HARD_CAP, should_continue_scan,
};
use crate::model::wallet::{Wallet, WalletSeedHash};
use crate::utils::egui_mpsc::SenderAsync;
use dash_sdk::dpp::identity::accessors::IdentityGettersV0;
use dash_sdk::dpp::key_wallet::ChildIndex;
use std::sync::{Arc, RwLock};

/// Number of authentication-key indices probed per identity index before
/// concluding no identity is registered there.
const AUTH_KEY_LOOKUP_WINDOW: u32 = 12;

/// The settings one gap-limited scan holds constant across every index it
/// probes, so a per-index call takes one argument instead of four.
struct ScanSettings<'a> {
    sdk: &'a dash_sdk::Sdk,
    /// The network the scan started on. A store is skipped if the active
    /// network changed since — defense-in-depth against an in-flight pass
    /// writing under the wrong network scope.
    scan_network: dash_sdk::dpp::dashcore::Network,
    /// Whether a cold auth-key cache miss may prompt for the passphrase.
    allow_prompt: bool,
    /// Whether the user asked for these identities, which decides whether the
    /// scan may store one they unloaded from this device.
    intent: DiscoveryIntent,
}

impl AppContext {
    /// Whether this network's wallet identity lookups can be proof-verified now.
    ///
    /// Reads this network's backend quorum gate, the exact condition the SDK
    /// context provider refuses proof reads on, rather than the connection
    /// status flag, which is shared between network contexts.
    pub(crate) fn wallet_identity_discovery_readiness(&self) -> DiscoveryReadiness {
        let proofs_ready = self
            .wallet_backend()
            .is_ok_and(|backend| backend.quorum_keys_ready());
        DiscoveryReadiness::assess(proofs_ready, self.connection_status.spv_status())
    }

    /// Admit an explicit identity search of the wallet `seed_hash`, or refuse it
    /// before it prompts for a password or sends a lookup if the network cannot
    /// answer yet. An admitted search is the retry the wallet's "cannot search
    /// yet" notice asks for, so it removes that notice.
    pub(super) fn admit_wallet_identity_search(
        &self,
        seed_hash: &WalletSeedHash,
    ) -> Result<(), TaskError> {
        discovery_admission(self.wallet_identity_discovery_readiness())?;
        self.clear_wallet_search_notice(seed_hash);
        Ok(())
    }

    /// Discover and load identities derived from a wallet by checking the
    /// network, with a rolling gap-limited lookahead.
    ///
    /// The scan starts at index 0 and keeps probing while it is within
    /// [`IDENTITY_GAP_LIMIT`](crate::model::identity_discovery::IDENTITY_GAP_LIMIT)
    /// indices of the highest index that produced an identity, so each new
    /// discovery extends the window. `seed_from_index`, together with the
    /// wallet's already-known identity indices, seeds that window so a
    /// prior-session high index is never missed even if the early indices are
    /// empty.
    ///
    /// `allow_prompt` controls the secret path: with `true` (the interactive
    /// search) a cold auth-key cache miss prompts for the passphrase; with
    /// `false` (the background sweep) a locked, protected wallet ends the pass
    /// with [`TaskError::AuthKeyUnlockRequired`] instead of prompting.
    ///
    /// A pass with failed lookups has not searched every index, so it returns
    /// the first such error once it has stored what it found. A lookup refused
    /// because it needs sync to finish ends the pass at once. Cancelling a
    /// password prompt also ends the pass immediately and reports how many
    /// identities were stored.
    /// A complete pass removes the wallet's "cannot search yet" notice.
    ///
    /// `intent` is a separate question from `allow_prompt` — whether the user
    /// asked for these identities, which decides whether a pass may store one
    /// they previously unloaded from this device. The post-unlock pass prompts
    /// for nothing and is still automatic, so the two are not interchangeable.
    ///
    /// When `progress` is `Some`, a [`BackendTaskSuccessResult::Progress`] event
    /// is sent before each probed index.
    pub(crate) async fn discover_identities_gap_limited(
        self: &Arc<Self>,
        wallet: &Arc<RwLock<Wallet>>,
        seed_from_index: u32,
        allow_prompt: bool,
        intent: DiscoveryIntent,
        progress: Option<&SenderAsync<TaskResult>>,
    ) -> Result<DiscoverySummary, TaskError> {
        use dash_sdk::platform::Fetch;
        use dash_sdk::platform::types::identity::NonUniquePublicKeyHashQuery;

        let sdk = self.sdk.load().as_ref().clone();
        let settings = ScanSettings {
            sdk: &sdk,
            scan_network: self.network,
            allow_prompt,
            intent,
        };
        let seed_hash = wallet.read()?.seed_hash();

        // Seed the rolling window from the explicit seed index and from any
        // identity already known to this wallet, so a high prior-session index
        // keeps the scan open long enough to re-reach it.
        let highest_known_index = {
            let guard = wallet.read()?;
            guard.identities.keys().copied().max()
        };
        let seed_window = match highest_known_index {
            Some(known) => Some(known.max(seed_from_index)),
            None if seed_from_index > 0 => Some(seed_from_index),
            None => None,
        };

        tracing::info!(
            seed = %hex::encode(seed_hash),
            seed_window = ?seed_window,
            allow_prompt,
            ?intent,
            "Starting gap-limited identity discovery for wallet"
        );

        let mut summary = DiscoverySummary::default();
        let mut highest_found = seed_window;
        let mut current_index = 0u32;
        let mut lookup_error: Option<TaskError> = None;
        let mut store_error: Option<TaskError> = None;
        let mut unconfirmed_saves = false;

        while should_continue_scan(current_index, highest_found) {
            if let Some(sender) = progress {
                let next = current_index.saturating_add(1);
                // Soft total: the current rolling-window upper bound (it grows
                // as identities are found), clamped to the hard cap. A rolling
                // scan has no fixed end, so this is a best-effort denominator.
                let soft_total = highest_found
                    .map_or(IDENTITY_GAP_LIMIT, |h| h.saturating_add(IDENTITY_GAP_LIMIT))
                    .saturating_add(1)
                    .min(IDENTITY_SCAN_HARD_CAP);
                sender
                    .send(TaskResult::interim_success(
                        self.network,
                        BackendTaskSuccessResult::Progress {
                            message: format!(
                                "Searching wallet identity index {next} of about {soft_total}."
                            ),
                            current: next,
                            total: soft_total,
                        },
                    ))
                    .await
                    .map_err(|_| TaskError::InternalSendError)?;
            }

            let mut fetched_identity = None;
            let mut matched_key_index = None;

            for key_index in 0..AUTH_KEY_LOOKUP_WINDOW {
                let public_key = match self
                    .resolve_identity_auth_pubkey(wallet, allow_prompt, current_index, key_index)
                    .await
                {
                    Ok(key) => key,
                    // A locked, protected wallet in the no-prompt path: skip the
                    // whole wallet — every later index needs the same seed.
                    Err(TaskError::AuthKeyUnlockRequired) => {
                        tracing::debug!(
                            seed = %hex::encode(seed_hash),
                            "Skipping locked wallet during background identity discovery"
                        );
                        return Err(TaskError::AuthKeyUnlockRequired);
                    }
                    Err(TaskError::SecretPromptCancelled) => {
                        return Err(TaskError::WalletIdentityDiscoveryCancelled {
                            stored: summary.stored,
                            unconfirmed_saves,
                        });
                    }
                    Err(e) => {
                        tracing::debug!(
                            error = %e,
                            current_index,
                            key_index,
                            "Could not derive auth key during discovery"
                        );
                        lookup_error.get_or_insert(e);
                        continue;
                    }
                };

                let key_hash = public_key.pubkey_hash().into();
                let query = NonUniquePublicKeyHashQuery {
                    key_hash,
                    after: None,
                };

                match dash_sdk::platform::Identity::fetch_with_metadata(&sdk, query, None).await {
                    Ok((Some(identity), metadata)) => {
                        fetched_identity = Some((identity, metadata.height));
                        matched_key_index = Some(key_index);
                        break;
                    }
                    Ok((None, _)) => continue,
                    Err(e) => {
                        tracing::debug!(
                            error = %e,
                            current_index,
                            key_index,
                            "Error querying identity during discovery"
                        );
                        let error = TaskError::from(e);
                        // Every later lookup fails the same way until sync ends.
                        if matches!(error, TaskError::MasternodeListNotReady { .. }) {
                            return Err(error);
                        }
                        lookup_error.get_or_insert(error);
                        continue;
                    }
                }
            }

            if let Some((identity, fetched_height)) = fetched_identity {
                let identity_id = identity.id();
                tracing::info!(
                    identity_id = %identity_id,
                    current_index,
                    key_index = ?matched_key_index,
                    "Discovered identity from wallet"
                );

                summary.found = summary.found.saturating_add(1);
                highest_found = Some(highest_found.map_or(current_index, |h| h.max(current_index)));

                match self
                    .upsert_discovered_identity(
                        &settings,
                        identity,
                        fetched_height,
                        wallet,
                        current_index,
                    )
                    .await
                {
                    Ok(true) => summary.stored = summary.stored.saturating_add(1),
                    // Found but deliberately not stored: an identity the user
                    // unloaded, or a network switch mid-scan. `found` still
                    // counts it, so the two numbers differ and the log says so.
                    Ok(false) => tracing::debug!(
                        identity_id = %identity_id,
                        "Discovered identity left unstored"
                    ),
                    Err(TaskError::NodeRequiresMasternodeImport {
                        identity_id,
                        node_type,
                    }) => {
                        summary.record_skipped_node(settings.intent, identity_id, node_type);
                    }
                    Err(TaskError::SecretPromptCancelled) => {
                        return Err(TaskError::WalletIdentityDiscoveryCancelled {
                            stored: summary.stored,
                            unconfirmed_saves,
                        });
                    }
                    Err(e) => {
                        // A failed store may already have written the identity record.
                        unconfirmed_saves = true;
                        self.report_discovered_identity_store_failure(identity_id, &e);
                        store_error.get_or_insert(e);
                    }
                }
            }

            current_index = current_index.saturating_add(1);
        }

        if let Some(error) = lookup_error {
            tracing::warn!(
                seed = %hex::encode(seed_hash),
                found = summary.found,
                stored = summary.stored,
                %error,
                "Gap-limited identity discovery incomplete: some lookups failed"
            );
            return Err(error);
        }

        tracing::info!(
            seed = %hex::encode(seed_hash),
            found = summary.found,
            stored = summary.stored,
            "Gap-limited identity discovery complete"
        );
        self.clear_wallet_search_notice(&seed_hash);

        finish_discovery(summary, intent, store_error)
    }

    /// Report a discovered identity that could not be stored. Most failures
    /// are logged only. A refresh blocked by partial password protection
    /// needs the user to act. A background pass has no screen to report it,
    /// so it also raises a warning banner
    /// that stays until dismissed (SEC-003).
    fn report_discovered_identity_store_failure(
        &self,
        identity_id: dash_sdk::platform::Identifier,
        error: &TaskError,
    ) {
        if matches!(
            error,
            TaskError::IdentityRefreshBlockedByPartialProtection { .. }
        ) {
            // `set_global` logs the banner itself.
            let banner = crate::ui::components::MessageBanner::set_global(
                self.egui_ctx(),
                error,
                crate::ui::MessageType::Warning,
            );
            banner.disable_auto_dismiss();
            self.egui_ctx().request_repaint();
            return;
        }
        tracing::warn!(
            identity_id = %identity_id,
            error = %error,
            "Failed to store discovered identity"
        );
    }

    /// Discover and load identities derived from a wallet on wallet unlock.
    ///
    /// Thin wrapper over [`Self::discover_identities_gap_limited`] that prompts
    /// for the seed if needed (the unlock gesture already implies user consent)
    /// and seeds the rolling window from `max_identity_index`.
    pub(crate) async fn discover_identities_from_wallet(
        self: &Arc<Self>,
        wallet: &Arc<RwLock<Wallet>>,
        max_identity_index: u32,
    ) -> Result<(), TaskError> {
        self.discover_identities_gap_limited(
            wallet,
            max_identity_index,
            true,
            DiscoveryIntent::Automatic,
            None,
        )
        .await?;
        Ok(())
    }

    /// Fetch, build, and store one discovered identity. Returns whether it was
    /// stored.
    ///
    /// The store itself is
    /// [`AppContext::store_discovered_identity`], which decides between
    /// refreshing an existing record and inserting a new one, carries the
    /// user's alias onto the freshly built identity (which never has one), and
    /// refuses an identity the user unloaded from this device unless `intent`
    /// says the user asked for it. Top-up history lives under a separate k/v
    /// key that no write here touches.
    ///
    /// `scan_network` is the network the scan started on. If the active network
    /// changed mid-scan, the store is skipped — defense-in-depth so an in-flight
    /// pass never writes a discovered identity under the wrong network scope.
    async fn upsert_discovered_identity(
        self: &Arc<Self>,
        settings: &ScanSettings<'_>,
        identity: dash_sdk::platform::Identity,
        fetched_height: u64,
        wallet: &Arc<RwLock<Wallet>>,
        identity_index: u32,
    ) -> Result<bool, TaskError> {
        if self.network != settings.scan_network {
            tracing::debug!("Network changed mid-scan; skipping store of discovered identity");
            return Ok(false);
        }

        let identity_id = identity.id();
        self.ensure_generic_identity_import(identity_id).await?;
        let seed_hash = wallet.read()?.seed_hash();

        let mut qualified_identity = self
            .build_qualified_identity_from_wallet(
                settings.sdk,
                identity,
                wallet,
                settings.allow_prompt,
                identity_index,
            )
            .await?;

        // One guarded call for both the refresh and the insert: the choice
        // between them, the unload check and the alias carry-over all happen
        // under a single hold of the identity's record lock, so a removal
        // cannot land between this pass's read and its write.
        let stored = self.store_discovered_identity(
            &mut qualified_identity,
            &Some((seed_hash, identity_index)),
            settings.intent,
            BalanceProvenance::ObservedAt(fetched_height),
        )?;

        adopt_discovered_identity(wallet, identity_index, &qualified_identity.identity, stored);

        if stored {
            tracing::info!(
                identity_id = %identity_id,
                "Successfully loaded discovered identity"
            );
        }
        Ok(stored)
    }

    /// Build a QualifiedIdentity from a fetched Identity with wallet key derivation paths.
    /// This matches identity public keys to wallet-derived keys and fetches DPNS names.
    async fn build_qualified_identity_from_wallet(
        &self,
        sdk: &dash_sdk::Sdk,
        identity: dash_sdk::platform::Identity,
        wallet: &Arc<RwLock<Wallet>>,
        allow_prompt: bool,
        identity_index: u32,
    ) -> Result<crate::model::qualified_identity::QualifiedIdentity, TaskError> {
        use crate::model::qualified_identity::encrypted_key_storage::{
            PrivateKeyData, WalletDerivationPath,
        };
        use crate::model::qualified_identity::qualified_identity_public_key::QualifiedIdentityPublicKey;
        use crate::model::qualified_identity::{
            IdentityStatus, IdentityType, PrivateKeyTarget, QualifiedIdentity,
        };
        use dash_sdk::dpp::identity::KeyType;
        use dash_sdk::dpp::identity::accessors::IdentityGettersV0;
        use dash_sdk::dpp::identity::identity_public_key::accessors::v0::IdentityPublicKeyGettersV0;
        use dash_sdk::dpp::key_wallet::bip32::{DerivationPath, KeyDerivationType};

        let seed_hash = wallet.read()?.seed_hash();

        // Get the highest key ID in the identity to know how many keys to derive
        let highest_key_id = identity.public_keys().keys().max().copied().unwrap_or(0);
        let key_scan_bound = discovered_key_scan_bound(highest_key_id);

        // Derive authentication keys from wallet and build lookup maps,
        // cache-first (one JIT scope on a cold cache).
        let (public_key_to_index, public_key_hash_to_index) = self
            .resolve_identity_auth_pubkeys_data_map(
                wallet,
                false,
                allow_prompt,
                identity_index,
                0..key_scan_bound,
            )
            .await?;

        // Match identity keys with wallet derivation paths
        let private_keys_map: std::collections::BTreeMap<_, _> = identity
            .public_keys()
            .iter()
            .filter_map(|(key_id, identity_key)| {
                // Try to match by full public key or by hash
                let matched_index = match identity_key.key_type() {
                    KeyType::ECDSA_SECP256K1 => public_key_to_index
                        .get(identity_key.data().as_slice())
                        .copied(),
                    KeyType::ECDSA_HASH160 => {
                        let hash: [u8; 20] = identity_key.data().as_slice().try_into().ok()?;
                        public_key_hash_to_index.get(&hash).copied()
                    }
                    _ => None,
                }?;

                let derivation_path = DerivationPath::identity_authentication_path(
                    self.network,
                    KeyDerivationType::ECDSA,
                    ChildIndex::new(identity_index).ok()?,
                    ChildIndex::new(matched_index).ok()?,
                );

                let wallet_derivation_path = WalletDerivationPath {
                    wallet_seed_hash: seed_hash,
                    derivation_path,
                };

                Some((
                    (PrivateKeyTarget::PrivateKeyOnMainIdentity, *key_id),
                    (
                        QualifiedIdentityPublicKey::from_identity_public_key_in_wallet(
                            identity_key.clone(),
                            Some(wallet_derivation_path.clone()),
                        ),
                        PrivateKeyData::AtWalletDerivationPath(wallet_derivation_path),
                    ),
                ))
            })
            .collect();

        // Fetch DPNS names for this identity
        let dpns_names = match self.fetch_owned_dpns_names(sdk, identity.id()).await {
            Ok(names) => names,
            Err(error) => {
                tracing::warn!(?error, "Failed to fetch DPNS names for identity");
                Vec::new()
            }
        };

        // Build the qualified identity
        let mut associated_wallets = std::collections::BTreeMap::new();
        associated_wallets.insert(seed_hash, Arc::clone(wallet));

        Ok(QualifiedIdentity {
            identity,
            associated_voter_identity: None,
            associated_operator_identity: None,
            associated_owner_key_id: None,
            identity_type: IdentityType::User,
            alias: None,
            private_keys: private_keys_map.into(),
            dpns_names,
            associated_wallets,
            secret_access: self.wallet_backend().ok().map(|b| b.secret_access()),
            wallet_index: Some(identity_index),
            top_ups: Default::default(),
            status: IdentityStatus::Unknown,
            network: self.network,
        })
    }
}

/// Adopt a discovered identity into the wallet's in-memory identity map, but
/// only when the store actually kept it.
///
/// The map is a second place a refused identity comes back. The wallet views
/// read it directly, so an identity the user unloaded would reappear there for
/// the rest of the session even with storage correctly refusing it — a gate
/// whose answer the caller ignores is a check-then-act with extra steps. The
/// outcome is a parameter rather than a caller-side `if` so the coupling is
/// enforced in one place and can be tested without a network.
fn adopt_discovered_identity(
    wallet: &Arc<RwLock<Wallet>>,
    identity_index: u32,
    identity: &dash_sdk::platform::Identity,
    stored: bool,
) {
    if !stored {
        return;
    }
    if let Ok(mut wallet_guard) = wallet.write() {
        wallet_guard
            .identities
            .insert(identity_index, identity.clone());
    }
}

/// The error an explicit wallet identity search returns at `readiness`, if any.
fn discovery_admission(readiness: DiscoveryReadiness) -> Result<(), TaskError> {
    match readiness {
        DiscoveryReadiness::Ready => Ok(()),
        DiscoveryReadiness::Syncing => Err(TaskError::WalletIdentityDiscoveryNotReady),
        DiscoveryReadiness::SyncStopped => Err(TaskError::WalletIdentityDiscoverySyncStopped),
    }
}

/// Exclusive key-index bound of the discovery scan: the shared seed-recovery
/// window plus one index of extra margin (the historical discovery bound).
pub(super) fn discovered_key_scan_bound(highest_key_id: u32) -> u32 {
    recovery_scan_bound(highest_key_id).saturating_add(1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::wallet::test_support::open_wallet;
    use dash_sdk::dpp::identity::Identity;
    use dash_sdk::dpp::version::PlatformVersion;
    use dash_sdk::platform::Identifier;

    /// Only a network that verifies proofs admits an explicit search.
    #[test]
    fn explicit_search_admission_names_the_way_forward() {
        assert!(discovery_admission(DiscoveryReadiness::Ready).is_ok());
        assert!(matches!(
            discovery_admission(DiscoveryReadiness::Syncing),
            Err(TaskError::WalletIdentityDiscoveryNotReady)
        ));
        assert!(matches!(
            discovery_admission(DiscoveryReadiness::SyncStopped),
            Err(TaskError::WalletIdentityDiscoverySyncStopped)
        ));
    }

    fn identity(byte: u8) -> Identity {
        Identity::create_basic_identity(Identifier::from([byte; 32]), PlatformVersion::latest())
            .expect("basic identity")
    }

    /// A refusal the caller ignores is not a refusal. Storage declining an
    /// unloaded identity is undone if the wallet's in-memory map adopts it
    /// anyway: the wallet views read that map directly, so the identity the
    /// user unloaded is back on screen until the app restarts.
    #[test]
    fn a_refused_discovery_leaves_the_wallets_identity_map_untouched() {
        let wallet = Arc::new(RwLock::new(open_wallet()));

        adopt_discovered_identity(&wallet, 3, &identity(7), false);

        assert!(
            wallet
                .read()
                .expect("read the wallet")
                .identities
                .is_empty(),
            "an identity the store refused must not enter the wallet's identity map",
        );
    }

    #[test]
    fn a_stored_discovery_is_adopted_at_its_derivation_index() {
        let wallet = Arc::new(RwLock::new(open_wallet()));

        adopt_discovered_identity(&wallet, 3, &identity(7), true);

        assert_eq!(
            wallet
                .read()
                .expect("read the wallet")
                .identities
                .get(&3)
                .map(|identity| identity.id()),
            Some(Identifier::from([7u8; 32])),
            "a stored identity must be adopted under the index it was found at",
        );
    }

    /// The shape `build_qualified_identity_from_wallet` yields for `stored`:
    /// the same identity, holding only the wallet-derivable key (id 3) as a
    /// derivation path, with no alias.
    fn wallet_only_rebuild_of(
        stored: &crate::model::qualified_identity::QualifiedIdentity,
    ) -> crate::model::qualified_identity::QualifiedIdentity {
        use crate::model::qualified_identity::PrivateKeyTarget::PrivateKeyOnMainIdentity;
        use crate::model::qualified_identity::encrypted_key_storage::KeyStorage;

        let mut rebuilt = stored.clone();
        rebuilt.alias = None;
        let mut wallet_keys = KeyStorage::default();
        for (placement, entry) in stored.private_keys.clone().into_entries() {
            if placement == (PrivateKeyOnMainIdentity, 3) {
                wallet_keys.insert_if_absent(placement, entry);
            }
        }
        rebuilt.private_keys = wallet_keys;
        rebuilt
    }

    /// SEC-102: automatic discovery on unlock/boot rebuilds the identity from
    /// the wallet alone. Storing that rebuild must not drop the keys the user
    /// added by hand — nor strip their password protection.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn automatic_discovery_keeps_manual_and_protected_keys() {
        use crate::context::test_staging::stage_identity_with_vaulted_keys;
        use crate::model::identity_discovery::DiscoveryIntent;
        use crate::model::qualified_identity::PrivateKeyTarget::PrivateKeyOnMainIdentity;
        use crate::model::secret::Secret;
        let secret_aa = crate::test_support::keys::secret_bytes();
        let secret_bb = crate::test_support::keys::secret_bytes();

        const PW: &str = "identity-object-passwordpw";
        let staged = stage_identity_with_vaulted_keys(secret_aa, secret_bb).await;
        let ctx = &staged.ctx;
        // Keys 1 and 2 are manual keys; seal them Tier-2 behind a password.
        ctx.protect_identity_keys(staged.id, Secret::new(PW), None)
            .expect("seal the identity Tier-2");
        ctx.set_identity_alias(&staged.id, Some("mine"))
            .expect("name the identity");
        let before = ctx
            .get_local_qualified_identity(&staged.id)
            .expect("read the staged identity")
            .expect("identity present");
        assert!(
            ctx.protected_identity_verify_scope(&before)
                .expect("read the verify scope")
                .is_some(),
            "precondition: the identity is password-protected",
        );

        let mut rebuilt = wallet_only_rebuild_of(&before);
        let stored = ctx
            .store_discovered_identity(
                &mut rebuilt,
                &None,
                DiscoveryIntent::Automatic,
                BalanceProvenance::Unobserved,
            )
            .expect("store the rediscovered identity");
        assert!(stored, "a listed identity is refreshed");

        let after = ctx
            .get_local_qualified_identity(&staged.id)
            .expect("read back")
            .expect("identity present");
        assert_eq!(
            after.private_keys.keys_set(),
            before.private_keys.keys_set(),
            "discovery must not drop keys it did not recreate",
        );
        for key_id in [1, 2] {
            assert!(
                after
                    .private_keys
                    .is_in_vault(&(PrivateKeyOnMainIdentity, key_id)),
                "manual key {key_id} must still point at its vault secret",
            );
        }
        assert!(
            ctx.protected_identity_verify_scope(&after)
                .expect("read the verify scope")
                .is_some(),
            "the identity must stay password-protected",
        );
        assert_eq!(after.alias.as_deref(), Some("mine"));
    }

    /// SEC-003: a background discovery pass that cannot refresh a partially
    /// protected identity tells the user, naming the identity, instead of
    /// only logging; other store failures stay in the log.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_refresh_blocked_by_partial_protection_is_shown_to_the_user() {
        use crate::context::test_staging::stage_identity_with_vaulted_keys;
        use crate::ui::components::message_banner::global_banner_texts;
        let secret_aa = crate::test_support::keys::secret_bytes();
        let secret_bb = crate::test_support::keys::secret_bytes();

        let staged = stage_identity_with_vaulted_keys(secret_aa, secret_bb).await;
        let ctx = &staged.ctx;

        ctx.report_discovered_identity_store_failure(
            staged.id,
            &TaskError::IdentityNotFoundLocally,
        );
        assert!(
            global_banner_texts(ctx.egui_ctx()).is_empty(),
            "an ordinary store failure stays in the log"
        );

        let blocked = TaskError::IdentityRefreshBlockedByPartialProtection {
            identity_id: staged.id,
        };
        ctx.report_discovered_identity_store_failure(staged.id, &blocked);
        assert_eq!(
            global_banner_texts(ctx.egui_ctx()),
            vec![blocked.to_string()],
            "the blocked refresh must reach the user"
        );
    }

    /// The unload marker still wins: a merge must never bring back an
    /// identity (and its keys) that the user removed from this device.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn automatic_discovery_still_refuses_an_unloaded_identity() {
        use crate::context::test_staging::stage_identity_with_vaulted_keys;
        use crate::model::identity_discovery::DiscoveryIntent;
        let secret_aa = crate::test_support::keys::secret_bytes();
        let secret_bb = crate::test_support::keys::secret_bytes();

        let staged = stage_identity_with_vaulted_keys(secret_aa, secret_bb).await;
        let ctx = &staged.ctx;
        let before = ctx
            .get_local_qualified_identity(&staged.id)
            .expect("read the staged identity")
            .expect("identity present");
        ctx.delete_local_qualified_identity(&staged.id)
            .expect("unload the identity");

        let mut rebuilt = wallet_only_rebuild_of(&before);
        let stored = ctx
            .store_discovered_identity(
                &mut rebuilt,
                &None,
                DiscoveryIntent::Automatic,
                BalanceProvenance::Unobserved,
            )
            .expect("a refusal is not an error");

        assert!(
            !stored,
            "discovery must refuse an identity the user unloaded"
        );
        assert!(
            ctx.get_local_qualified_identity(&staged.id)
                .expect("read back")
                .is_none(),
            "the refused identity must stay off disk",
        );
    }
}

fn finish_discovery(
    summary: crate::model::identity_discovery::DiscoverySummary,
    intent: crate::model::identity_discovery::DiscoveryIntent,
    store_error: Option<TaskError>,
) -> Result<crate::model::identity_discovery::DiscoverySummary, TaskError> {
    if intent == crate::model::identity_discovery::DiscoveryIntent::UserRequested
        && summary.stored == 0
        && summary.first_node.is_none()
        && let Some(error) = store_error
    {
        return Err(error);
    }
    Ok(summary)
}

#[cfg(test)]
mod discovery_store_failure_tests {
    use super::*;
    use crate::model::identity_discovery::{DiscoveryIntent, DiscoverySummary};

    #[test]
    fn discovery_interactive_preserves_store_error() {
        let result = finish_discovery(
            DiscoverySummary {
                found: 1,
                ..Default::default()
            },
            DiscoveryIntent::UserRequested,
            Some(TaskError::WalletKeyDerivationPathNotFound),
        );
        assert!(matches!(
            result,
            Err(TaskError::WalletKeyDerivationPathNotFound)
        ));
    }

    #[test]
    fn discovery_store_failure_preserves_handoff_and_partial_success() {
        for summary in [
            DiscoverySummary {
                found: 2,
                stored: 1,
                ..Default::default()
            },
            DiscoverySummary {
                found: 2,
                skipped_nodes: 1,
                first_node: Some((
                    dash_sdk::platform::Identifier::from([42; 32]),
                    crate::model::qualified_identity::IdentityType::Evonode,
                )),
                ..Default::default()
            },
        ] {
            assert_eq!(
                finish_discovery(
                    summary,
                    DiscoveryIntent::UserRequested,
                    Some(TaskError::WalletKeyDerivationPathNotFound)
                )
                .unwrap(),
                summary
            );
        }
    }

    #[test]
    fn discovery_automatic_store_failure_remains_silent() {
        assert!(
            finish_discovery(
                DiscoverySummary {
                    found: 1,
                    ..Default::default()
                },
                DiscoveryIntent::Automatic,
                Some(TaskError::WalletKeyDerivationPathNotFound)
            )
            .is_ok()
        );
    }
}
