//! Address bootstrap and post-unlock warmup: deriving addresses, reconciling
//! managed identities, warming auth-key caches, and queuing identity discovery.

use super::*;
use crate::model::identity_discovery::{DiscoveryIntent, DiscoveryReadiness};

/// How often a queued wallet identity discovery re-checks whether the
/// masternode list has synced.
const MASTERNODES_READY_POLL_INTERVAL: std::time::Duration = std::time::Duration::from_secs(1);

impl AppContext {
    /// Whether `wallet` still needs its bootstrap address set derived.
    ///
    /// `true` for a fresh wallet (no known addresses) or one created with only
    /// a Core address (no Platform-payment addresses yet). Idempotent: a
    /// fully-bootstrapped wallet returns `false`.
    fn wallet_needs_bootstrap(guard: &Wallet) -> bool {
        // INTENTIONAL: Bootstrap checks only PlatformPayment address
        // type. Other platform address types may trigger redundant
        // re-derivation, but `bootstrap_known_addresses` is idempotent so this
        // is safe.
        let has_platform_addresses = guard.watched_addresses.values().any(|info| {
            info.path_reference == crate::model::wallet::DerivationPathReference::PlatformPayment
        });
        guard.known_addresses.is_empty() || !has_platform_addresses
    }

    /// Bootstrap a wallet's address set from a borrowed HD seed.
    ///
    /// The sync bridge used by the **fresh-register** path only
    /// ([`Self::register_wallet`]): a just-created or just-imported wallet's
    /// seed is in the caller's hand from construction, so it is passed in by
    /// borrow rather than read from any parked field — an open `Wallet` parks
    /// no seed (R3). The borrow is fanned down into the seed-as-parameter
    /// [`Wallet::bootstrap_known_addresses`]; no `bootstrap_*` child reaches
    /// back into the wallet for a seed. A locked wallet is skipped and
    /// bootstraps later via [`Self::bootstrap_wallet_addresses_jit`] once its
    /// seed is resolvable through the chokepoint.
    pub fn bootstrap_wallet_addresses(&self, wallet: &Arc<RwLock<Wallet>>, seed: &[u8; 64]) {
        if let Ok(mut guard) = wallet.write() {
            if !guard.is_open() {
                tracing::debug!("Skipping address bootstrap for locked wallet");
                return;
            }
            if Self::wallet_needs_bootstrap(&guard) {
                tracing::info!(wallet = %hex::encode(guard.seed_hash()), "Bootstrapping wallet addresses");
                guard.bootstrap_known_addresses(seed, self);
            }
        }
    }

    /// Bootstrap a wallet's address set by resolving its HD seed just-in-time
    /// through the [`SecretAccess`](crate::wallet_backend::SecretAccess)
    /// chokepoint, holding one `with_secret_session` for the whole bootstrap
    /// run.
    ///
    /// The async sibling of [`Self::bootstrap_wallet_addresses`] for the
    /// cold-boot path. To preserve the prompt-free startup contract it operates
    /// only on wallets whose seed already resolves without asking the user — an
    /// unprotected wallet (resolved via the chokepoint's no-passphrase
    /// fast-path) or a protected one whose seed the user already promoted to the
    /// session cache on unlock. A still-locked protected wallet is left for its
    /// unlock gesture to bootstrap, exactly as before; this method never forces
    /// a passphrase prompt at startup.
    ///
    /// This is also the W2 cold-boot reconciliation point: inside
    /// the same prompt-free seed scope it registers any wallet present in DET
    /// sidecars but absent from the upstream SPV persistor (migrated installs,
    /// wallets created before the fix, post-reset), so received funds become
    /// visible without a launch-time password prompt. Registration is
    /// independent of address bootstrap: an already-bootstrapped wallet that
    /// was never registered upstream still gets registered here.
    pub async fn bootstrap_wallet_addresses_jit(&self, wallet: &Arc<RwLock<Wallet>>) {
        let Ok(backend) = self.wallet_backend() else {
            return;
        };
        let seed_hash = {
            let Ok(guard) = wallet.read() else {
                return;
            };
            // Gate on the open seed being resolvable prompt-free: an open
            // wallet at cold boot is either unprotected (no-prompt fast-path) or
            // already session-cached via the unlock gesture. A locked protected
            // wallet is skipped to avoid a surprise startup prompt.
            if !guard.is_open() {
                return;
            }
            guard.seed_hash()
        };

        // An open wallet always enters the seed scope: shielded key binding runs
        // on every cold boot and `ensure_shielded_bound` is idempotent (upstream
        // does an in-memory check and returns immediately when already bound), so
        // there is no cheap pre-check that would let us skip the scope. Address
        // bootstrap and upstream registration are re-checked inside the scope, so
        // entering with nothing to do is harmless. The upstream 60 s
        // ShieldedSyncManager loop picks up any newly bound wallets automatically.
        let wallet = Arc::clone(wallet);
        // The whole bootstrap is one operation Clear Database cannot run
        // under, admitted before the seed is read. Admission waits out a
        // running clear, which forgets the wallet; the bootstrap then stops
        // instead of registering and binding it again.
        let admission = backend.shielded_operation_admission().await;
        if !self.wallet_context().contains_hd(&seed_hash) {
            tracing::debug!(
                wallet = %hex::encode(seed_hash),
                "Wallet bootstrap dropped; the wallet was cleared while it waited"
            );
            return;
        }
        let result = backend
            .secret_access()
            .with_secret_session(
                &crate::wallet_backend::SecretScope::HdSeed { seed_hash },
                async |session| {
                    let plaintext = session.plaintext();
                    let seed = plaintext
                        .expose_hd_seed()
                        .ok_or(TaskError::WalletLocked)?;
                    if let Ok(mut guard) = wallet.write() {
                        // Re-check under the write lock: a concurrent bootstrap
                        // may have run between the read above and here.
                        if Self::wallet_needs_bootstrap(&guard) {
                            tracing::info!(wallet = %hex::encode(seed_hash), "Bootstrapping wallet addresses (JIT seed)");
                            guard.bootstrap_known_addresses(seed, self);
                        }
                    }
                    // W2 cold-boot reconciliation: register with the upstream
                    // SPV backend if this wallet is not yet known to it, using
                    // the seed already open in this scope. Idempotent and
                    // genesis-floored so pre-existing deposits are found.
                    // Best-effort — a failure is retried on the
                    // next boot.
                    if let Err(error) = backend.ensure_upstream_registered(&seed_hash, seed).await {
                        tracing::warn!(
                            wallet = %hex::encode(seed_hash),
                            %error,
                            "W2 upstream registration failed; will retry at next cold boot"
                        );
                    }
                    // Identity reconcile: register every DET-known wallet-owned
                    // identity into the upstream manager so identity ops (top-up)
                    // can find them. Seed-free, idempotent; runs after the wallet
                    // is upstream-registered. Best-effort — retried next boot/unlock.
                    self.reconcile_managed_identities(&backend, &seed_hash).await;
                    // Lazily bind Orchard ZIP-32 keys for this wallet.
                    // Best-effort — a failure only defers the first shielded op prompt.
                    // The upstream ShieldedSyncManager 60s loop picks up any newly
                    // bound wallets automatically; no manual sync trigger needed.
                    if let Err(error) = backend
                        .ensure_shielded_bound_admitted(&admission, &seed_hash, seed)
                        .await
                    {
                        tracing::debug!(
                            wallet = %hex::encode(seed_hash),
                            %error,
                            "Shielded bind deferred; will retry on next unlock"
                        );
                    } else {
                        // Keys are bound, so the receive address is now readable
                        // from the upstream key slot. Cache it for the frame loop.
                        self.cache_shielded_receive_address(&backend, &seed_hash).await;
                    }
                    // Register every established contact's DIP-15 receiving
                    // account so SPV watches the addresses each contact pays us
                    // at. Seed-bearing (the receiving path is hardened) and
                    // reachable only here where the seed is already open, so a
                    // locked wallet is skipped, never prompted. Best-effort;
                    // re-runs every boot/unlock because upstream keeps contact
                    // accounts in runtime state only.
                    self.register_established_contact_accounts(&backend, &seed_hash, seed)
                        .await;
                    // D4b lazy warm: populate the identity-auth public-key
                    // cache for the identities this wallet already knows, in
                    // the same prompt-free seed scope, so the steady-state
                    // identity-auth reads are seed-free. Best-effort — a warm
                    // failure only forgoes the optimisation.
                    if let Ok(guard) = wallet.read() {
                        self.warm_auth_pubkey_cache(&backend, &guard, seed, seed_hash);
                    }
                    Ok(())
                },
            )
            .await;
        if let Err(e) = result {
            tracing::debug!(
                wallet = %hex::encode(seed_hash),
                error = %e,
                "JIT address bootstrap skipped"
            );
        }
    }

    /// Publish `seed_hash`'s shielded receive address into the frame-safe
    /// snapshot the Shielded tab reads ([`AppContext::shielded_receive_address`]).
    ///
    /// Reads Orchard **account 0** — the only account DET binds and the only one
    /// its spend path (`shielded_transfer(.., 0, ..)`) can spend from — through
    /// the upstream-owned key slot, so the address shown is derived from the very
    /// `OrchardKeySet` the coordinator scans with. Runs on the async backend
    /// side, never in the frame loop.
    ///
    /// Best-effort: an unbound wallet or a malformed payload leaves the snapshot
    /// untouched and the tab keeps its "not ready yet" copy rather than showing a
    /// stale or unusable address.
    pub(super) async fn cache_shielded_receive_address(
        &self,
        backend: &WalletBackend,
        seed_hash: &WalletSeedHash,
    ) {
        let raw = match backend.shielded_default_address(seed_hash, 0).await {
            Ok(Some(raw)) => raw,
            Ok(None) => {
                tracing::debug!(
                    wallet = %hex::encode(seed_hash),
                    "Shielded receive address unavailable; wallet has no bound Orchard account 0"
                );
                return;
            }
            Err(error) => {
                tracing::debug!(
                    wallet = %hex::encode(seed_hash),
                    %error,
                    "Shielded receive address read failed; will retry on next boot/unlock"
                );
                return;
            }
        };
        match crate::model::address::encode_shielded_address(&raw, self.network) {
            Ok(address) => {
                if let Ok(mut cache) = self.shielded_addresses.lock() {
                    cache.insert(*seed_hash, address);
                }
            }
            Err(error) => tracing::warn!(
                wallet = %hex::encode(seed_hash),
                %error,
                "Shielded receive address could not be encoded; leaving it unset"
            ),
        }
    }

    /// Register every DET-known, wallet-owned identity for `seed_hash` into the
    /// upstream `IdentityManager`, so identity ops that look identities up there
    /// (currently: top-up) find them instead of raising `IdentityNotFound`.
    ///
    /// Best-effort, idempotent, and **seed-free** — a per-identity failure is
    /// logged and never aborts the rest. Called inside
    /// [`Self::bootstrap_wallet_addresses_jit`]'s seed scope after upstream
    /// registration (the seam reached from both cold boot and unlock); the seed
    /// is not used, so it is also safe while the wallet is locked.
    pub(super) async fn reconcile_managed_identities(
        &self,
        backend: &WalletBackend,
        seed_hash: &WalletSeedHash,
    ) {
        use dash_sdk::dpp::identity::accessors::IdentityGettersV0;
        let identities = match self.load_local_qualified_identities_for_wallet(seed_hash) {
            Ok(identities) => identities,
            Err(error) => {
                tracing::warn!(
                    wallet = %hex::encode(seed_hash),
                    %error,
                    "Identity reconcile: sidecar read failed; will retry next boot/unlock"
                );
                return;
            }
        };
        let mut added = 0usize;
        for qi in &identities {
            let Some(index) = qi.wallet_index else {
                continue;
            };
            match backend
                .ensure_identity_managed(seed_hash, &qi.identity, index)
                .await
            {
                Ok(true) => added += 1,
                Ok(false) => {}
                Err(error) => tracing::debug!(
                    identity = %qi.identity.id(),
                    %error,
                    "Identity reconcile deferred; will retry next boot/unlock"
                ),
            }
        }
        if added > 0 {
            tracing::info!(
                wallet = %hex::encode(seed_hash),
                added,
                "Reconciled DET identities into the upstream manager"
            );
        }
    }

    /// Run [`Self::reconcile_managed_identities`] for every loaded wallet.
    ///
    /// For identities stored after their wallet's bootstrap already ran — the
    /// bootstrap reconcile cannot have seen them. Best-effort and seed-free.
    pub(crate) async fn reconcile_managed_identities_for_loaded_wallets(&self) {
        let Ok(backend) = self.wallet_backend() else {
            return;
        };
        let seed_hashes: Vec<WalletSeedHash> = {
            let wallets = self.wallet_context().wallets();
            wallets.keys().copied().collect()
        };
        for seed_hash in &seed_hashes {
            self.reconcile_managed_identities(&backend, seed_hash).await;
        }
    }

    /// Two-way reconcile between DET's wallet-less identities and the
    /// upstream store's unowned scope: registers every DET-known wallet-less
    /// identity upstream doesn't have yet (backfilling nodes stored before
    /// that registration existed, and retrying any whose write-through
    /// failed), and withdraws every upstream registration whose sidecar
    /// record is gone — a removal lost to a crash or storage error between
    /// [`AppContext::delete_local_qualified_identity`](crate::context::AppContext::delete_local_qualified_identity)'s
    /// synchronous attempt and its upstream write. Masternode/evonode nodes
    /// are the expected case, but any wallet-less identity DET stores takes
    /// this path.
    ///
    /// Wallet-independent by design: it runs once per boot even on an install
    /// with no wallets at all, which is exactly the masternode-operator case.
    /// Best-effort and idempotent — a failure is logged and retried next boot.
    ///
    /// Compared by id on both sides, so DET hydrates a full identity —
    /// decoding the blob and touching the secret vault — only for an id this
    /// pass is actually about to register:
    /// [`AppContext::local_wallet_less_identity_ids`](crate::context::AppContext::local_wallet_less_identity_ids)
    /// is a pre-decode scan. The upstream half is not:
    /// [`WalletBackend::unowned_identity_ids`](crate::wallet_backend::WalletBackend::unowned_identity_ids)
    /// decodes each row it then reduces to an id, because upstream exposes no
    /// id-only read of the unowned scope — one row per wallet-less identity,
    /// so the cost stays with this device's node count.
    ///
    /// Neither snapshot is taken atomically with the other, so an identity
    /// written between them reads as the opposite of what it is — a stale
    /// registration, or a wallet-less identity that has since gained a wallet.
    /// Both loops re-check candidates under their identity record guard.
    /// Listed identities retain their parent row until per-wallet reconciliation
    /// promotes it; deleting the unowned row would cascade through DET metadata.
    pub(super) fn reconcile_unowned_identities(&self, backend: &WalletBackend) {
        self.reconcile_unowned_identities_seamed(backend, || {});
    }

    /// [`Self::reconcile_unowned_identities`] with a seam between its two id
    /// snapshots — the window a concurrent insert lands in. Production passes
    /// a no-op; the race test stores an identity there.
    pub(super) fn reconcile_unowned_identities_seamed(
        &self,
        backend: &WalletBackend,
        between_snapshots: impl FnOnce(),
    ) {
        let wallet_less = match self.local_wallet_less_identity_ids() {
            Ok(ids) => ids,
            Err(error) => {
                tracing::warn!(
                    %error,
                    "Unowned-identity reconcile skipped; sidecar id scan failed, will retry at next boot"
                );
                return;
            }
        };
        between_snapshots();
        let registered = match backend.unowned_identity_ids() {
            Ok(ids) => ids,
            Err(error) => {
                tracing::warn!(
                    %error,
                    "Unowned-identity reconcile skipped; upstream unowned-scope read failed, will retry at next boot"
                );
                return;
            }
        };

        let mut added = 0usize;
        for id in wallet_less.difference(&registered) {
            // Same guard and re-read as the withdrawal loop below, against the
            // mirror-image race: an identity that gained a wallet since the id
            // scan must not be registered as belonging to none. Upstream's row
            // cannot answer that — an insert carrying a wallet hint writes none
            // — so only the sidecar can, and only if it is read again.
            let lock = self.identity_record_lock(*id);
            let _record_guard = lock
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            match self.stored_identity_is_wallet_less(id) {
                Ok(true) => {}
                Ok(false) => continue,
                Err(error) => {
                    tracing::debug!(
                        identity = %id,
                        %error,
                        "Unowned-identity registration skipped; the sidecar re-check failed, will retry at next boot"
                    );
                    continue;
                }
            }
            match self.get_local_qualified_identity(id) {
                Ok(Some(qi)) => match backend.ensure_identity_unowned(&qi.identity) {
                    Ok(true) => added += 1,
                    Ok(false) => {}
                    // Permanent, not deferred: nothing on either side moves on
                    // its own, so every boot lands here again.
                    Err(TaskError::UnownedIdentityMirrorMissing { .. }) => tracing::warn!(
                        identity = %id,
                        "Identity is stored as belonging to no wallet, but the wallet store holds no wallet-free row for it and will not take one. If a wallet holds this identity, removing that wallet removes this record too. Load the identity from the wallet that holds it to repair this."
                    ),
                    Err(error) => tracing::debug!(
                        identity = %id,
                        %error,
                        "Unowned-identity registration deferred; will retry at next boot"
                    ),
                },
                // Raced with a concurrent delete between the id scan above and
                // here; nothing left to register.
                Ok(None) => {}
                Err(error) => tracing::debug!(
                    identity = %id,
                    %error,
                    "Unowned-identity hydration failed; will retry at next boot"
                ),
            }
        }
        if added > 0 {
            tracing::info!(
                added,
                "Registered wallet-less identities with the wallet store"
            );
        }

        let mut removed = 0usize;
        for id in registered.difference(&wallet_less) {
            // A listed identity still needs its parent row, including while
            // its wallet ownership awaits durable promotion.
            let lock = self.identity_record_lock(*id);
            let _record_guard = lock
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            match self.is_identity_listed(id) {
                Ok(true) => continue,
                Ok(false) => {}
                Err(error) => {
                    tracing::debug!(
                        identity = %id,
                        %error,
                        "Unowned-identity removal skipped; the sidecar re-check failed, will retry at next boot"
                    );
                    continue;
                }
            }
            match backend.remove_unowned_identity(id) {
                Ok(()) => removed += 1,
                Err(error) => tracing::debug!(
                    identity = %id,
                    %error,
                    "Unowned-identity removal deferred; will retry at next boot"
                ),
            }
        }
        if removed > 0 {
            tracing::info!(
                removed,
                "Withdrew stale wallet-less registrations from the wallet store"
            );
        }
    }

    /// Register the DIP-15 receiving accounts of every established contact of
    /// every identity on `seed_hash`, so SPV watches the addresses each contact
    /// pays us at. Best-effort — a failure is logged and retried next unlock.
    ///
    /// Called inside [`Self::bootstrap_wallet_addresses_jit`]'s seed scope, so
    /// the seed is already open and a locked wallet is never reached.
    async fn register_established_contact_accounts(
        &self,
        backend: &WalletBackend,
        seed_hash: &WalletSeedHash,
        seed: &[u8; 64],
    ) {
        let pairs = self.established_contact_pairs(backend, seed_hash).await;
        match backend
            .register_contact_receiving_accounts(seed_hash, seed, &pairs)
            .await
        {
            Ok(0) => {}
            Ok(count) => tracing::info!(
                wallet = %hex::encode(seed_hash),
                count,
                "Registered contact receiving accounts for watching"
            ),
            Err(error) => tracing::debug!(
                wallet = %hex::encode(seed_hash),
                %error,
                "Contact receiving-account registration deferred; will retry next unlock"
            ),
        }
    }

    /// Collect `(owner, contact)` identity-id pairs for every accepted contact
    /// of each local identity whose DashPay wallet is `seed_hash`.
    async fn established_contact_pairs(
        &self,
        backend: &WalletBackend,
        seed_hash: &WalletSeedHash,
    ) -> Vec<(
        dash_sdk::platform::Identifier,
        dash_sdk::platform::Identifier,
    )> {
        use dash_sdk::dpp::identity::accessors::IdentityGettersV0;
        use dash_sdk::platform::Identifier;

        let Ok(identities) = self.load_local_qualified_identities() else {
            return Vec::new();
        };
        let view = backend.dashpay_view();
        let mut pairs = Vec::new();
        for identity in &identities {
            if identity.dashpay_wallet_seed_hash().as_ref() != Some(seed_hash) {
                continue;
            }
            let owner = identity.identity.id();
            for contact in view.contacts(&owner).await {
                if contact.contact_status != ContactStatus::Accepted {
                    continue;
                }
                if let Ok(contact_id) = Identifier::from_bytes(&contact.contact_identity_id) {
                    pairs.push((owner, contact_id));
                }
            }
        }
        pairs
    }

    /// Warm the identity-authentication public-key cache (D4b) for the
    /// identities this wallet already knows.
    ///
    /// Called from inside the JIT bootstrap's `with_secret_session` scope,
    /// so the borrowed seed is already in hand and no extra prompt is
    /// raised. Derives the first [`AUTH_PUBKEY_WARM_KEY_COUNT`] auth keys
    /// per known identity index and persists them in one whole-blob write.
    /// Identities discovered later warm lazily on the read path's cold-fill.
    /// Best-effort: a derivation or persist failure is logged and skipped,
    /// because the read path self-heals regardless.
    fn warm_auth_pubkey_cache(
        &self,
        backend: &WalletBackend,
        wallet: &Wallet,
        seed: &[u8; 64],
        seed_hash: WalletSeedHash,
    ) {
        let network = self.network;
        let view = backend.auth_pubkey_cache();
        let cache = view.get(network, &seed_hash);
        let mut derived = Vec::new();

        for &identity_index in wallet.identities.keys() {
            for key_index in 0..AUTH_PUBKEY_WARM_KEY_COUNT {
                if cache.get(network, identity_index, key_index).is_some() {
                    continue;
                }
                match wallet.identity_authentication_ecdsa_public_key_from_seed(
                    seed,
                    network,
                    identity_index,
                    key_index,
                ) {
                    Ok(public_key) => derived.push((identity_index, key_index, public_key)),
                    Err(error) => {
                        tracing::debug!(
                            wallet = %hex::encode(seed_hash),
                            identity_index,
                            key_index,
                            %error,
                            "Skipping auth-pubkey warm for one key"
                        );
                    }
                }
            }
        }

        if derived.is_empty() {
            return;
        }
        // Merge into the freshest blob: the snapshot above may be stale.
        let merged = view.update(network, &seed_hash, |cache| {
            for (identity_index, key_index, public_key) in &derived {
                cache.insert(network, *identity_index, *key_index, public_key);
            }
        });
        if let Err(e) = merged {
            tracing::debug!(
                wallet = %hex::encode(seed_hash),
                error = %e,
                "Failed to persist warmed auth-pubkey cache"
            );
        }
    }

    /// Queue automatic, gap-limited identity discovery for every open wallet,
    /// once per SPV session.
    ///
    /// Fired when Platform becomes reachable (masternode list `Synced`). A
    /// single [`AtomicBool`](std::sync::atomic::AtomicBool) latch makes it run at
    /// most once per session — a re-entrant nudge (e.g. a repeated readiness
    /// event) is a no-op until [`stop_spv`](Self::stop_spv) clears the latch on
    /// the next reconnect.
    ///
    /// Locked, password-protected wallets are skipped here: the sweep runs with
    /// `allow_prompt = false`, so it never pops a passphrase modal for a wallet
    /// the user has not unlocked. Such a wallet is picked up later, with the
    /// user's consent, when it is unlocked
    /// (see [`Self::queue_wallet_identity_discovery`]).
    pub fn queue_all_wallets_identity_discovery(self: &Arc<Self>) {
        use std::sync::atomic::Ordering;

        // One-shot per session: skip if already fired.
        if self
            .identity_autodiscovery_fired
            .swap(true, Ordering::SeqCst)
        {
            tracing::debug!("All-wallets identity discovery already ran this session; skipping");
            return;
        }

        // Snapshot only open wallets — a locked protected wallet hydrates closed
        // (`is_open() == false`) and is skipped so the background sweep cannot
        // trigger a passphrase prompt.
        let open_wallets = self.open_wallets();

        if open_wallets.is_empty() {
            tracing::debug!("No open wallets to run automatic identity discovery for");
            return;
        }

        tracing::info!(
            wallet_count = open_wallets.len(),
            "Starting automatic identity discovery for all open wallets"
        );

        for wallet in open_wallets {
            let ctx = Arc::clone(self);
            let _ = self
                .subtasks
                .spawn_sync("all_wallets_identity_discovery", async move {
                    if let Err(error) = ctx
                        .discover_identities_gap_limited(
                            &wallet,
                            0,
                            false,
                            DiscoveryIntent::Automatic,
                            None,
                        )
                        .await
                    {
                        if matches!(error, TaskError::AuthKeyUnlockRequired) {
                            tracing::info!(
                                "Automatic identity discovery skipped a wallet that must be unlocked first"
                            );
                        } else {
                            tracing::warn!(
                                %error,
                                "Automatic identity discovery failed for a wallet"
                            );
                        }
                    }
                });
        }
    }

    /// Queue gap-limited identity discovery for a single wallet the user just
    /// unlocked, so a wallet that was locked during the all-wallets sweep still
    /// gets discovered this session.
    ///
    /// Independent of the once-per-session `identity_autodiscovery_fired` latch
    /// (that guards the all-wallets sweep, not per-wallet unlock). Gated on
    /// Platform readiness: if the masternode list is not yet `Synced`, this is a
    /// no-op — the wallet is now open, so the upcoming all-wallets sweep covers
    /// it. The user is present for the unlock, so `allow_prompt = true`; no
    /// prompt occurs anyway because the unlock just promoted the seed to the
    /// session cache. Idempotent with the sweep: discovery is
    /// update-preserving-alias, so a double-run is harmless.
    pub fn queue_unlocked_wallet_identity_discovery(
        self: &Arc<Self>,
        wallet: &Arc<RwLock<Wallet>>,
    ) {
        let ctx = Arc::clone(self);
        let wallet = Arc::clone(wallet);
        let _ = self
            .subtasks
            .spawn_sync("unlocked_wallet_identity_discovery", async move {
                ctx.discover_unlocked_wallet_identities(&wallet).await;
            });
    }

    /// Discover identities after unlock while the wallet seed remains available.
    pub(super) async fn discover_unlocked_wallet_identities(
        self: &Arc<Self>,
        wallet: &Arc<RwLock<Wallet>>,
    ) {
        let readiness = self.wallet_identity_discovery_readiness();
        if readiness != DiscoveryReadiness::Ready {
            tracing::debug!(
                ?readiness,
                "Platform not ready yet; deferring unlocked-wallet identity discovery to the all-wallets sweep"
            );
            return;
        }

        if let Err(error) = self
            .discover_identities_gap_limited(wallet, 0, true, DiscoveryIntent::Automatic, None)
            .await
        {
            tracing::warn!(
                %error,
                "Identity discovery failed for the just-unlocked wallet"
            );
        }
    }

    /// Wait for this network's proof gate, not the readiness flag shared by
    /// GUI networks. Returns `false` if the app shuts down first.
    pub(super) async fn wait_for_masternodes_ready(&self) -> bool {
        if self.wallet_identity_discovery_readiness() != DiscoveryReadiness::Ready {
            tracing::debug!(
                "Masternode list not synced yet; holding wallet identity discovery until it is"
            );
        }
        while self.wallet_identity_discovery_readiness() != DiscoveryReadiness::Ready {
            tokio::select! {
                _ = self.subtasks.cancellation_token.cancelled() => return false,
                _ = tokio::time::sleep(MASTERNODES_READY_POLL_INTERVAL) => {}
            }
        }
        true
    }

    /// Queue automatic discovery of identities derived from a wallet.
    /// Checks identity indices 0 through max_identity_index for existing identities on the network.
    ///
    /// The pass waits for the masternode list: an earlier lookup fails proof
    /// verification and gets the queried node banned. The all-wallets sweep is
    /// no substitute — it may already have run and ignores `max_identity_index`.
    pub fn queue_wallet_identity_discovery(
        self: &Arc<Self>,
        wallet: &Arc<RwLock<Wallet>>,
        max_identity_index: u32,
    ) {
        let ctx = Arc::clone(self);
        let wallet_clone = Arc::clone(wallet);
        let _ = self
            .subtasks
            .spawn_sync("wallet_identity_discovery", async move {
                if !ctx.wait_for_masternodes_ready().await {
                    return;
                }
                if let Err(error) = ctx
                    .discover_identities_from_wallet(&wallet_clone, max_identity_index)
                    .await
                {
                    tracing::warn!(
                        %error,
                        "Failed to discover identities from wallet"
                    );
                }
            });
    }

    pub async fn bootstrap_loaded_wallets(self: &Arc<Self>) {
        // Ahead of the per-wallet passes and independent of them: wallet-less
        // identities exist on installs with no wallet at all.
        if let Ok(backend) = self.wallet_backend() {
            self.reconcile_unowned_identities(&backend);
            // Resumes vault-key deletes an earlier removal couldn't finish,
            // but only for identities already off the roster — the ones no
            // UI retry can still reach.
            self.resume_pending_vault_cleanups();
        }

        let wallets: Vec<_> = {
            let guard = self.wallet_context().wallets();
            guard.values().cloned().collect()
        };

        let status = self.migration_status();
        let total = wallets.len() as u32;
        for (index, wallet) in wallets.iter().enumerate() {
            // Closing the app stops the pass between wallets, never inside
            // one: a wallet's bootstrap writes upstream registration and key
            // bindings, and the next start runs the whole pass again.
            if self.subtasks.cancellation_token.is_cancelled() {
                break;
            }
            status.set_wallet_load(Some((index as u32 + 1, total)));
            self.bootstrap_wallet_addresses_jit(wallet).await;
        }
        status.set_wallet_load(None);
    }

    /// Update this wallet's owned Platform addresses from a proof-verified SDK
    /// response, pinned at `proof_height` so an older sync cannot undo it.
    pub(crate) fn update_wallet_platform_address_info_from_sdk(
        &self,
        seed_hash: WalletSeedHash,
        address_infos: &dash_sdk::query_types::AddressInfos,
        proof_height: u64,
    ) -> Result<(), TaskError> {
        let wallet_arc = self.wallet_arc(&seed_hash)?;

        let mut wallet = wallet_arc.write()?;
        // Responses also contain recipient addresses belonging to other wallets.
        // Ownership comes from the wallet's derivation paths, not its balance cache.
        let owned_addresses: std::collections::BTreeSet<_> = wallet
            .platform_addresses(self.network)
            .into_iter()
            .map(|(_, platform_address)| platform_address)
            .collect();

        for (platform_addr, maybe_info) in address_infos.iter() {
            if owned_addresses.contains(platform_addr)
                && let Some(info) = maybe_info
            {
                // Convert PlatformAddress to core Address using the network
                let core_addr = platform_addr.to_address_with_network(self.network);

                wallet.apply_pinned_platform_address_info(
                    core_addr.clone(),
                    info.balance,
                    info.nonce,
                    proof_height,
                );

                tracing::debug!(
                    "Updated platform address {} balance={} nonce={} from SDK response",
                    core_addr,
                    info.balance,
                    info.nonce
                );
            }
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::test_support::test_app_context;
    use dash_sdk::dpp::address_funds::PlatformAddress;
    use dash_sdk::query_types::{AddressInfo, AddressInfos};

    #[test]
    fn sdk_address_balances_remain_scoped_to_owning_wallet() {
        let dir = tempfile::tempdir().expect("temp dir");
        let ctx = test_app_context(dir.path());
        let mut wallets = Vec::new();
        let mut response = AddressInfos::new();
        for balance in [205_741_823_420, 68_892_360] {
            let seed = crate::test_support::keys::seed();
            let mut wallet = Wallet::new_from_seed(seed, ctx.network, None, None).expect("wallet");
            let address = wallet
                .generate_platform_receive_address_with_seed(&seed, ctx.network)
                .expect("platform address");
            let platform_address = PlatformAddress::try_from(address.clone()).expect("address");
            response.insert(
                platform_address,
                Some(AddressInfo {
                    address: platform_address,
                    balance,
                    nonce: 2,
                }),
            );
            let seed_hash = wallet.seed_hash();
            let wallet = Arc::new(RwLock::new(wallet));
            ctx.wallet_context()
                .insert_test_wallet(seed_hash, wallet.clone());
            wallets.push((seed_hash, wallet, address, balance));
        }
        let external = PlatformAddress::P2pkh([0x99; 20]);
        response.insert(
            external,
            Some(AddressInfo {
                address: external,
                balance: 900,
                nonce: 1,
            }),
        );

        // Identity-to-address transfers return recipients from multiple wallets.
        for (seed_hash, _, _, _) in &wallets {
            ctx.update_wallet_platform_address_info_from_sdk(*seed_hash, &response, 10)
                .expect("update");
        }
        for (seed_hash, wallet, address, balance) in &wallets {
            assert_eq!(
                ctx.platform_balance_duffs(seed_hash),
                balance / dash_sdk::dpp::balances::credits::CREDITS_PER_DUFF,
                "the wallet total follows a refresh of its addresses"
            );
            let wallet = wallet.read().expect("wallet");
            assert_eq!(
                wallet.total_platform_balance(),
                *balance,
                "Another wallet's address must not inflate the available balance"
            );
            assert_eq!(wallet.platform_address_info.len(), 1);
            let info = wallet
                .get_platform_address_info(address)
                .expect("owned balance");
            assert_eq!(info.nonce, 2);
        }

        // A later spend must still refresh the owner's balance down to zero.
        let (seed_hash, wallet, address, _) = &wallets[1];
        let platform_address = PlatformAddress::try_from(address.clone()).expect("address");
        response.insert(
            platform_address,
            Some(AddressInfo {
                address: platform_address,
                balance: 0,
                nonce: 3,
            }),
        );
        ctx.update_wallet_platform_address_info_from_sdk(*seed_hash, &response, 11)
            .expect("update spent address");
        let wallet = wallet.read().expect("wallet");
        assert_eq!(wallet.total_platform_balance(), 0);
        assert_eq!(
            wallet
                .get_platform_address_info(address)
                .expect("owned balance")
                .nonce,
            3
        );
    }

    /// A spend applied from an SDK proof keeps the proof's height, so a sync
    /// pass older than the spend cannot bring back the pre-spend figure.
    #[test]
    fn sdk_proof_update_is_pinned_against_older_syncs() {
        let dir = tempfile::tempdir().expect("temp dir");
        let ctx = test_app_context(dir.path());
        let seed = rand::random::<[u8; 64]>();
        let mut wallet = Wallet::new_from_seed(seed, ctx.network, None, None).expect("wallet");
        let address = wallet
            .generate_platform_receive_address_with_seed(&seed, ctx.network)
            .expect("platform address");
        wallet.apply_pinned_platform_address_info(address.clone(), 90_000, 2, 600);
        let platform_address = PlatformAddress::try_from(address.clone()).expect("address");
        let seed_hash = wallet.seed_hash();
        let wallet = Arc::new(RwLock::new(wallet));
        ctx.wallet_context()
            .insert_test_wallet(seed_hash, wallet.clone());

        let mut response = AddressInfos::new();
        response.insert(
            platform_address,
            Some(AddressInfo {
                address: platform_address,
                balance: 0,
                nonce: 3,
            }),
        );
        ctx.update_wallet_platform_address_info_from_sdk(seed_hash, &response, 700)
            .expect("update spent address");
        wallet
            .write()
            .expect("wallet")
            .apply_pinned_platform_address_info(address.clone(), 90_000, 2, 500);

        let wallet = wallet.read().expect("wallet");
        let info = wallet
            .get_platform_address_info(&address)
            .expect("address info");
        assert_eq!((info.balance, info.nonce), (0, 3));
    }
}
