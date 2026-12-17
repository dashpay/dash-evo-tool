use super::AppContext;
use crate::backend_task::error::{IdentitySaveWarning, TaskError};
use crate::model::identity_discovery::DiscoveryIntent;
use crate::model::qualified_identity::{
    DPNSNameInfo, IdentityStatus, IdentityType, PrivateKeyTarget, QualifiedIdentity,
};
use crate::model::wallet::{Wallet, WalletSeedHash};
use crate::wallet_backend::{DetKv, DetScope, KvAdapterError};
use dash_sdk::dpp::balances::credits::Credits;
use dash_sdk::dpp::dashcore::Network;
use dash_sdk::dpp::identity::KeyID;
use dash_sdk::dpp::identity::accessors::IdentityGettersV0;
use dash_sdk::dpp::platform_value::string_encoding::Encoding;
#[cfg(test)]
use dash_sdk::dpp::voting::vote_choices::resource_vote_choice::ResourceVoteChoice;
use dash_sdk::platform::Identifier;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard, RwLock};

mod balance_watermark;
mod import_keys;
mod migration;
#[cfg(test)]
use migration::{KeystoreMigration, migrate_keystore_to_vault};

/// Identity blob slot, scoped to [`DetScope::Identity`]. One entry per
/// identity; the identity id is carried by the scope, so the key is a
/// fixed slot inside the upstream `meta_identity` table.
const IDENTITY_KEY: &str = "det:identity:v1";

/// Versioned key for the user's custom identity ordering. Holds a single
/// `Vec<[u8; 32]>` of identity IDs in display order. Lives in
/// [`DetScope::Global`] because it spans every identity. Bumping the
/// version suffix is a deliberate breaking change.
const IDENTITY_ORDER_KEY: &str = "det:identity_order:v1";

/// Global enumeration index: the complete set of stored identity ids.
/// [`DetScope::Identity`] has no cross-identity listing, so this Global
/// slot is the authoritative roster the load paths iterate. Maintained
/// on every identity insert and delete. Distinct from
/// [`IDENTITY_ORDER_KEY`], which is a user-ordering view that may lag the
/// full set.
const IDENTITY_INDEX_KEY: &str = "det:identity_index:v1";

/// Top-up history slot, scoped to [`DetScope::Identity`]. One entry per
/// identity; the identity id is carried by the scope.
const TOP_UPS_KEY: &str = "det:top_ups:v1";

/// Durable removal manifest, retained until both vault keys and owner sidecars
/// are cleared. Key placements remain readable after the identity blob is gone.
/// [`DetScope::Global`] is deliberate, not incidental: `purge_identity_scope`
/// only ever mutates [`DetScope::Identity`], so a manifest filed there would
/// share fate with the very state a partial `purge_identity_scope` failure
/// can destroy — the one case this manifest exists to survive. Key shape:
/// `det:vault_cleanup_pending:v1:<identity_b58>`.
const VAULT_CLEANUP_PENDING_PREFIX: &str = "det:vault_cleanup_pending:v1:";

/// Per-identity marker recording that the user deliberately unloaded an
/// identity from this device. Global-scoped for the same reason the
/// vault-cleanup manifest is: an `Identity`-scoped key is reaped by
/// [`purge_identity_scope`] and the upstream cascade at exactly the moment
/// this record needs to start existing.
const IDENTITY_UNLOADED_PREFIX: &str = "det:identity_unloaded:v1:";

/// Whether all secondary local data of a removed identity was cleared: its
/// DashPay and token-list sidecars, username records and pending votes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum IdentitySidecarCleanup {
    Complete,
    Incomplete,
}

impl IdentitySidecarCleanup {
    pub(crate) fn is_incomplete(self) -> bool {
        self == Self::Incomplete
    }

    /// Preserve incomplete cleanup as a typed error for callers that cannot
    /// represent the richer partial-success outcome.
    fn require_complete(self) -> std::result::Result<(), TaskError> {
        match self {
            Self::Complete => Ok(()),
            Self::Incomplete => Err(TaskError::IdentitySidecarCleanupIncomplete),
        }
    }
}

fn sidecar_cleanup_outcome(
    dashpay: Result<(), TaskError>,
    token_list: Result<(), TaskError>,
    identifier: &Identifier,
) -> IdentitySidecarCleanup {
    let mut incomplete = false;
    if let Err(error) = dashpay {
        incomplete = true;
        tracing::warn!(
            identity_id = %identifier,
            ?error,
            "Removed identity left its DashPay contact overlays behind"
        );
    }
    if let Err(error) = token_list {
        incomplete = true;
        tracing::warn!(
            identity_id = %identifier,
            ?error,
            "Removed identity left its token list preferences behind"
        );
    }
    if incomplete {
        IdentitySidecarCleanup::Incomplete
    } else {
        IdentitySidecarCleanup::Complete
    }
}

fn identity_unloaded_key(id: &[u8; 32]) -> String {
    format!(
        "{IDENTITY_UNLOADED_PREFIX}{}",
        Identifier::from(*id).to_string(Encoding::Base58)
    )
}

fn vault_cleanup_pending_key(id: &[u8; 32]) -> String {
    format!(
        "{VAULT_CLEANUP_PENDING_PREFIX}{}",
        Identifier::from(*id).to_string(Encoding::Base58)
    )
}

/// Recover the identity id named by a vault-cleanup manifest key, for the
/// boot-time sweep that enumerates every manifest without already knowing
/// which identities they belong to. `None` for anything that is not a
/// well-formed manifest key — a corrupt or foreign entry is skipped rather
/// than treated as fatal, so it never blocks the sweep from resuming every
/// other pending cleanup.
fn parse_vault_cleanup_pending_key(key: &str) -> Option<[u8; 32]> {
    let suffix = key.strip_prefix(VAULT_CLEANUP_PENDING_PREFIX)?;
    Identifier::from_string(suffix, Encoding::Base58)
        .ok()
        .map(|id| id.to_buffer())
}

/// Serializable mirror of [`PrivateKeyTarget`] for the vault-cleanup
/// manifest. [`PrivateKeyTarget`] itself derives `bincode::{Encode, Decode}`
/// for the vault blob's own wire format, not `serde` — the k/v sidecar is
/// serde-based, so the manifest needs its own small serializable shape.
///
/// `DetKv` encodes values with `bincode::serde::encode_to_vec`, which is
/// positional (see `wallet_backend/kv.rs`'s `SCHEMA_VERSION` doc comment):
/// this enum's wire representation is its variants' *declaration order*,
/// not their names. Adding a variant is fine (compiler-caught at every
/// match site); reordering or removing an existing one silently re-labels
/// every already-persisted manifest entry to the wrong key target —
/// nothing decoding it would notice.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
enum StoredPrivateKeyTarget {
    Main,
    Voter,
    Operator,
}

impl From<PrivateKeyTarget> for StoredPrivateKeyTarget {
    fn from(target: PrivateKeyTarget) -> Self {
        match target {
            PrivateKeyTarget::PrivateKeyOnMainIdentity => Self::Main,
            PrivateKeyTarget::PrivateKeyOnVoterIdentity => Self::Voter,
            PrivateKeyTarget::PrivateKeyOnOperatorIdentity => Self::Operator,
        }
    }
}

impl From<StoredPrivateKeyTarget> for PrivateKeyTarget {
    fn from(target: StoredPrivateKeyTarget) -> Self {
        match target {
            StoredPrivateKeyTarget::Main => Self::PrivateKeyOnMainIdentity,
            StoredPrivateKeyTarget::Voter => Self::PrivateKeyOnVoterIdentity,
            StoredPrivateKeyTarget::Operator => Self::PrivateKeyOnOperatorIdentity,
        }
    }
}

/// Map a k/v adapter failure to the identity-blob storage error.
fn identity_err(source: KvAdapterError) -> TaskError {
    TaskError::IdentityStorage { source }
}

/// Map a k/v adapter failure to the top-up-history storage error.
fn top_up_err(source: KvAdapterError) -> TaskError {
    TaskError::TopUpHistoryStorage { source }
}

/// Merge `top_ups` into the stored history of `identity_id` (read-merge-write).
///
/// Callers hold a partial view of the history — the top-up flow carries only
/// the entry it just confirmed, and the legacy-data
/// import carries only what `data.db` held — so a replacing write would drop
/// every entry the caller never saw. On a colliding index the caller's value
/// wins: it is the fresher of the two. Removal is not expressible here; the
/// purge path deletes the whole key instead.
fn save_top_ups_in(
    kv: &DetKv,
    identity_id: &[u8; 32],
    top_ups: &std::collections::BTreeMap<u32, u64>,
) -> std::result::Result<(), TaskError> {
    let scope = DetScope::Identity(identity_id);
    let mut merged = kv
        .get::<std::collections::BTreeMap<u32, u64>>(scope, TOP_UPS_KEY)
        .map_err(top_up_err)?
        .unwrap_or_default();
    merged.extend(top_ups.iter().map(|(index, amount)| (*index, *amount)));
    kv.put(scope, TOP_UPS_KEY, &merged).map_err(top_up_err)
}

/// Decode a stored bincode'd [`QualifiedIdentity`] blob, attaching the
/// active network. The encoder skips `status` / `network` (rehydrated by
/// callers) and `associated_wallets` / `top_ups` (filled by callers from
/// the wallet map and the top-up k/v entry).
fn decode_stored_identity(
    bytes: &[u8],
    network: Network,
) -> std::result::Result<QualifiedIdentity, TaskError> {
    let mut qi = QualifiedIdentity::from_bytes(bytes).map_err(|detail| {
        // `QualifiedIdentity::from_bytes` only fails when bincode decode
        // fails. Re-derive a typed `DecodeError` so the wrapper carries a
        // structured cause instead of a stringified one.
        TaskError::IdentityEncoding {
            source: bincode::error::DecodeError::OtherString(detail),
        }
    })?;
    qi.network = network;
    Ok(qi)
}

/// Persisted shape of a local identity entry. The [`QualifiedIdentity`]
/// itself is stored as its own bincode encoding (`to_bytes()`), with the
/// network-scoped metadata that the pre-C7 SQLite schema kept in dedicated
/// columns alongside. Fields that the encoder skips (status, network) are
/// rehydrated from the wrapper at read time.
#[derive(Serialize, Deserialize)]
struct StoredQualifiedIdentity {
    /// `QualifiedIdentity::to_bytes()` — bincode of the inner struct.
    /// Carries everything `Encode` writes: identity, alias, private keys,
    /// DPNS names, voter/operator associations.
    qi_bytes: Vec<u8>,
    /// Identity status (created/active/etc.). Held outside `qi_bytes`
    /// because the bincode shape deliberately omits status — matches the
    /// pre-C7 column-vs-blob split.
    status: u8,
    /// Identity type label (`User` / `Masternode` / `Evonode`). Stored
    /// alongside the blob so filter queries (voting, user-only) avoid a
    /// full decode pass.
    identity_type: String,
    /// Wallet seed-hash this identity was loaded from, if any. Mirrors
    /// the nullable `wallet` column the SQLite schema carried.
    wallet_hash: Option<[u8; 32]>,
    /// Account index within `wallet_hash`. `Some` iff `wallet_hash` is
    /// also `Some` (mirrors the pre-C7 `CHECK` constraint).
    wallet_index: Option<u32>,
}

/// What an identity's stored record already claims about its wallet scope.
///
/// Read by [`AppContext::stored_wallet_scope`], whose docs explain why the
/// wallet-free and no-record cases must not be answered alike.
#[derive(Debug)]
enum StoredWalletScope {
    /// A record naming the wallet that owns this identity, and its index in it.
    Linked(WalletSeedHash, u32),
    /// A record that already claims this identity belongs to no wallet.
    WalletLess,
    /// No record, or one whose wallet fields do not amount to a link — either
    /// way, nothing on file says where this identity belongs.
    Unestablished,
}

impl std::fmt::Debug for StoredQualifiedIdentity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // `qi_bytes` is the bincode of a `QualifiedIdentity`, which carries
        // raw private keys — never print it. Emit only the length and the
        // non-secret metadata.
        f.debug_struct("StoredQualifiedIdentity")
            .field("qi_bytes", &"[redacted]")
            .field("qi_bytes_len", &self.qi_bytes.len())
            .field("status", &self.status)
            .field("identity_type", &self.identity_type)
            .field("wallet_hash", &self.wallet_hash)
            .field("wallet_index", &self.wallet_index)
            .finish()
    }
}

/// Serializes every read-modify-write of [`IDENTITY_INDEX_KEY`].
///
/// The roster is a single blob rewritten wholesale, so two identities being
/// listed or delisted at the same time race on it: each pass reads the whole
/// index, edits its own entry, and writes the result back over its peer's.
/// The per-identity `identity_record_lock` cannot close that window — it
/// serializes writers of the *same* identity, while this race is between
/// writers of *different* ones.
///
/// A lost entry is not cosmetic. [`AppContext::resume_pending_vault_cleanups`]
/// treats absence from this roster as proof an identity was removed and
/// deletes its vault keys, so an import whose write is clobbered hands a live
/// identity's private keys to the next boot's sweep. One process-wide lock
/// rather than a per-context field because the mutators are free functions
/// reached from contexts and bare [`DetKv`] handles alike; the writes are
/// user-paced (import, removal), so serializing them globally costs nothing.
///
/// # Lock order
///
/// An identity's `identity_record_lock` is OUTER, this lock is INNER —
/// [`AppContext::insert_local_qualified_identity`] and
/// [`AppContext::delete_local_qualified_identity`] both already hold the
/// record lock when their index write takes this one, so that is the order
/// every path must keep. Never acquire a record lock while holding this one,
/// and never hold it across an `await` or any call that can reach the index
/// again — `std::sync::Mutex` is not reentrant, so a second acquisition on
/// this thread self-deadlocks. Only
/// [`AppContext::delete_all_local_qualified_identities_in_devnet`] holds it
/// across other work, and every call it makes there (`clear_identity_vault_keys`,
/// `purge_identity_scope`) touches the vault and Identity-scoped keys only,
/// never the roster and never a record lock.
static IDENTITY_INDEX_LOCK: Mutex<()> = Mutex::new(());

/// Acquire [`IDENTITY_INDEX_LOCK`]. A poisoned lock guards no invariant of its
/// own — the k/v store holds the state — so the guard is taken regardless.
fn lock_identity_index() -> MutexGuard<'static, ()> {
    // Counted only for the probe the calling thread attached itself to, so a
    // fixture waiting on "my peer is parked here" cannot be answered by an
    // unrelated test's lock traffic. Dropped once the lock is acquired.
    #[cfg(test)]
    let _waiting =
        crate::context::lock_probe::enter_wait(crate::context::lock_probe::LockSite::RosterWait);
    IDENTITY_INDEX_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Read the Global identity-id enumeration index. Returns an empty
/// vector when the index has never been written.
///
/// Callers that go on to write the index back, or that act irreversibly on
/// the answer, must hold [`lock_identity_index`] across both halves.
fn load_identity_index(kv: &DetKv) -> std::result::Result<Vec<[u8; 32]>, TaskError> {
    Ok(kv
        .get::<Vec<[u8; 32]>>(DetScope::Global, IDENTITY_INDEX_KEY)
        .map_err(identity_err)?
        .unwrap_or_default())
}

/// Stored credit balance of every wallet-owned identity, summed per wallet.
fn sum_identity_credits_by_wallet(
    kv: &DetKv,
    network: Network,
) -> std::result::Result<BTreeMap<WalletSeedHash, Credits>, TaskError> {
    let mut totals: BTreeMap<WalletSeedHash, Credits> = BTreeMap::new();
    for id in load_identity_index(kv)? {
        let Some(stored) = kv
            .get::<StoredQualifiedIdentity>(DetScope::Identity(&id), IDENTITY_KEY)
            .map_err(identity_err)?
        else {
            continue;
        };
        let (Some(wallet_hash), Some(_)) = (stored.wallet_hash, stored.wallet_index) else {
            continue;
        };
        let credits = decode_stored_identity(&stored.qi_bytes, network)?
            .identity
            .balance();
        let total = totals.entry(wallet_hash).or_default();
        *total = total.saturating_add(credits);
    }
    Ok(totals)
}

/// Whether `identity_id` is on the Global enumeration index.
///
/// Read under [`lock_identity_index`] so the answer is never a half-written
/// roster. Callers hold the identity's record guard, keeping the documented
/// order — record OUTER, index INNER.
fn identity_is_listed(kv: &DetKv, identity_id: &[u8; 32]) -> std::result::Result<bool, TaskError> {
    let _index_guard = lock_identity_index();
    Ok(load_identity_index(kv)?.contains(identity_id))
}

/// Add `identity_id` to the Global enumeration index if absent. No-op
/// when the id is already tracked, so repeated inserts stay idempotent.
fn index_add_identity(kv: &DetKv, identity_id: &[u8; 32]) -> std::result::Result<(), TaskError> {
    let _index_guard = lock_identity_index();
    let mut index = load_identity_index(kv)?;
    if index.contains(identity_id) {
        return Ok(());
    }
    index.push(*identity_id);
    kv.put(DetScope::Global, IDENTITY_INDEX_KEY, &index)
        .map_err(identity_err)
}

/// Remove `identity_id` from the Global enumeration index. No-op when
/// the id is not present.
fn index_remove_identity(kv: &DetKv, identity_id: &[u8; 32]) -> std::result::Result<(), TaskError> {
    let _index_guard = lock_identity_index();
    let mut index = load_identity_index(kv)?;
    let before = index.len();
    index.retain(|id| id != identity_id);
    if index.len() == before {
        return Ok(());
    }
    kv.put(DetScope::Global, IDENTITY_INDEX_KEY, &index)
        .map_err(identity_err)
}

/// Retire a completed removal; a failed bookkeeping delete is safe to retry.
fn clear_vault_cleanup_manifest(kv: &DetKv, id: &[u8; 32]) {
    if let Err(error) = kv
        .delete(DetScope::Global, &vault_cleanup_pending_key(id))
        .map_err(identity_err)
    {
        tracing::warn!(
            identity = %Identifier::from(*id),
            %error,
            "Identity cleanup completed but its manifest could not be cleared; the next boot retries it"
        );
    }
}

/// Find an existing password-protected (Tier-2) key of this identity, as a
/// [`SecretScope`](crate::wallet_backend::secret_prompt::SecretScope) suitable
/// for verifying the identity's password when sealing a newly-added key.
/// `None` when the identity has no protected key — i.e. the identity
/// is keyless and the default path applies.
fn find_protected_identity_key_scope(
    secret_store: &Arc<platform_wallet_storage::secrets::SecretStore>,
    id: &[u8; 32],
    qi: &QualifiedIdentity,
    retained_keys: impl IntoIterator<Item = (PrivateKeyTarget, KeyID)>,
) -> Result<Option<crate::wallet_backend::secret_prompt::SecretScope>, TaskError> {
    use crate::wallet_backend::secret_prompt::SecretScope;
    use crate::wallet_backend::secret_seam::SecretScheme;
    let view = crate::wallet_backend::IdentityKeyView::new(secret_store, *id);
    for (target, key_id) in qi.private_keys.keys_set().into_iter().chain(retained_keys) {
        if view.scheme(&target, key_id)? == SecretScheme::Protected {
            return Ok(Some(SecretScope::IdentityKey {
                identity_id: *id,
                target,
                key_id,
            }));
        }
    }
    Ok(None)
}

/// Encode `qi` for at-rest storage with every resident plaintext private key
/// moved into the secret vault FIRST, leaving `InVault` placeholders in the
/// returned blob. A freshly inserted or updated identity never writes
/// `Clear` / `AlwaysClear` key bytes to `det-app.sqlite`.
///
/// Funds-safe ordering: the vault `store_all` happens BEFORE the bytes are
/// produced. On a vault-write failure the error propagates and the caller
/// persists nothing — never plaintext, never `InVault` placeholders without the
/// backing vault entries. Operates on a clone so the caller's in-memory
/// identity keeps its resident keys (signing continues this session). A blob
/// with no plaintext keys (already migrated / watch-only) encodes unchanged.
fn encode_identity_blob_vault_first(
    secret_store: &Arc<platform_wallet_storage::secrets::SecretStore>,
    id: &[u8; 32],
    qi: &QualifiedIdentity,
    retained_keys: impl IntoIterator<Item = (PrivateKeyTarget, KeyID)>,
) -> std::result::Result<Vec<u8>, TaskError> {
    // No resident plaintext ⇒ nothing to vault and nothing to rewrite; encode
    // the borrow directly without a clone (the steady-state, already-`InVault`
    // identity that callers re-save unchanged).
    if !qi.private_keys.has_plaintext_for_vault() {
        return Ok(qi.to_bytes());
    }
    // Fail-closed: a password-protected identity must NEVER acquire a
    // keyless key. If any existing key is Tier-2, refuse to move new plaintext
    // into the vault keyless — the add-key path seals the new key Tier-2 under
    // the identity's password and marks it `InVault` first, so a correctly-sealed
    // add never reaches this branch. This closes the silent-plaintext-key leak.
    //
    // A Mixed identity (some keys Tier-2, some still resident plaintext) hits
    // this same guard on a plain re-save — e.g. an alias edit — so the re-save
    // fails closed until "Finish protecting" reseals the remaining keys under
    // the identity password. This is intended secure behavior, not a regression.
    if find_protected_identity_key_scope(secret_store, id, qi, retained_keys)?.is_some() {
        return Err(TaskError::IdentityKeyProtectionDowngrade);
    }
    let mut qi = qi.clone();
    let taken = qi.private_keys.take_plaintext_for_vault();
    crate::wallet_backend::IdentityKeyView::new(secret_store, *id).store_all(&taken)?;
    Ok(qi.to_bytes())
}

fn purge_identity_scope(kv: &DetKv, id: &[u8; 32]) -> std::result::Result<(), TaskError> {
    let scope = DetScope::Identity(id);
    kv.delete(scope, IDENTITY_KEY).map_err(identity_err)?;
    kv.delete(scope, TOP_UPS_KEY).map_err(top_up_err)?;
    kv.delete(scope, balance_watermark::BALANCE_WATERMARK_KEY)
        .map_err(identity_err)?;
    Ok(())
}

/// `qualified_identity` as its record write may store it: carrying the newer
/// stored balance when its own is only a copy read earlier (see
/// [`balance_watermark`]). A write that observed a balance adopts it first,
/// through [`AppContext::adopt_balance_observation_locked`].
fn with_reconciled_balance<'a>(
    kv: &DetKv,
    id: &[u8; 32],
    record_exists: bool,
    qualified_identity: &'a QualifiedIdentity,
) -> std::result::Result<std::borrow::Cow<'a, QualifiedIdentity>, TaskError> {
    use dash_sdk::dpp::identity::accessors::IdentitySettersV0;
    let carried = qualified_identity.identity.balance();
    let kept = balance_watermark::reconcile_stored_balance(
        kv,
        id,
        record_exists,
        carried,
        crate::model::identity_balance::BalanceProvenance::Unobserved,
    )?;
    if kept == carried {
        return Ok(std::borrow::Cow::Borrowed(qualified_identity));
    }
    let mut pinned = qualified_identity.clone();
    pinned.identity.set_balance(kept);
    Ok(std::borrow::Cow::Owned(pinned))
}

#[cfg(feature = "testing")]
thread_local! {
    static ROSTER_LOADS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

impl AppContext {
    /// Full roster reads ([`Self::load_local_qualified_identities`]) made on
    /// this thread, for tests that bound how often a frame reads the roster.
    #[cfg(feature = "testing")]
    pub fn roster_loads_on_this_thread() -> usize {
        ROSTER_LOADS.with(std::cell::Cell::get)
    }

    /// Whether the previous version's preserved `data.db` holds any identity of
    /// this network.
    ///
    /// The gate on the stranded-key recovery offer, and the only condition
    /// under which that offer can ever find something. A fresh install answers
    /// `false` — its `data.db` either does not exist or was created without the
    /// legacy `identity` table — while an upgraded one answers `true` for as
    /// long as the rows are there, which is forever: recovery never deletes
    /// them.
    ///
    /// Probed at most once per context: the file is a read-only artifact, so
    /// the answer cannot change under the session. A probe that fails arms the
    /// offer rather than retiring it — the detection task reports its own typed
    /// error, whereas a silent `false` would withdraw a recovery the user's
    /// data still supports.
    pub(crate) fn has_legacy_identities(&self) -> bool {
        *self.legacy_identities_present.get_or_init(|| {
            match crate::database::legacy_import::local_identities_exist(
                &self.db.locked_conn(),
                self.network,
            ) {
                Ok(found) => found,
                Err(error) => {
                    tracing::warn!(
                        target = "context::identity_db",
                        network = %self.network,
                        error = ?error,
                        "Could not tell whether the previous version's data holds identities; offering key recovery anyway",
                    );
                    true
                }
            }
        })
    }

    /// Insert (or replace) a local qualified identity in the per-network
    /// wallet k/v store under [`DetScope::Identity`]. Mirrors pre-C7
    /// `INSERT OR REPLACE` semantics — wallet association is overwritten
    /// from the passed-in hint. Also registers the id in the Global
    /// enumeration index so the load-all paths can find it.
    ///
    /// One condition on that overwrite: `wallet_hash: None` is written against
    /// a *verified* unowned mirror — [`Self::mirror_identity_unowned`]
    /// returning `Ok`, which means the wallet store was read back and holds
    /// the wallet-free row — or, failing that, only where the record already
    /// claims to be wallet-free (the branches below, which is where an
    /// unverified rewrite is confined). Upstream files one row per identity
    /// and will not re-scope a wallet-owned one, so a `wallet_hash: None`
    /// record written without that proof may sit under some wallet's
    /// `ON DELETE CASCADE` while claiming to be out of its reach — removing
    /// that wallet would then take this record with it.
    ///
    /// No mirror error carries that proof, so none of them is trusted with the
    /// claim. What the failure costs depends on what the identity's record
    /// ([`Self::stored_wallet_scope`]) already says:
    ///
    /// - **Linked to a wallet** — the link is kept against the caller's `None`
    ///   hint, and once the write lands the user is told. The outcome differs
    ///   from what was asked for and only a retry (or loading the identity
    ///   from its wallet) changes it, because a kept association takes the
    ///   record out of the wallet-less set
    ///   `AppContext::reconcile_unowned_identities` drives off, so no boot
    ///   revisits it. This is at worst a **mislabel, not a
    ///   loss**: if the mirror write was merely lost (upstream swallows a
    ///   persist failure into `Ok(())`, so a lost write and a refused one are
    ///   indistinguishable here) there is no upstream row for any `ON DELETE
    ///   CASCADE` to reach, and the identity keeps a wallet link it may not
    ///   deserve until the operation is retried.
    /// - **Already wallet-free** — the write proceeds, and once it lands the
    ///   user is told. It restates a claim the record already carries rather than
    ///   making one, so the field the mirror guards does not change and
    ///   refusing would only forfeit the rest of the write; the divergence it
    ///   leaves — DET calling the identity wallet-free where the wallet store
    ///   will not — outlives the write regardless, so it is reported rather
    ///   than left silent. Masternodes and evonodes are wallet-less by design
    ///   and refresh through here, so this is the common path.
    /// - **Nothing on file** — the write is refused with the mirror's own
    ///   error and nothing is persisted, since a wallet-free record here would
    ///   be this method's invention rather than anything it can stand on.
    ///
    /// The underlying k/v store offers no multi-key transaction, so the
    /// enumeration index is written *before* the blob. The ordering makes a
    /// mid-operation failure self-healing: a dangling index entry that points
    /// at a not-yet-written blob is skipped by every reader
    /// ([`Self::load_identities_filtered`] / [`Self::load_identity_order`]
    /// `continue` on a missing blob), and the next successful insert fills it
    /// in. The reverse order would instead hide a written identity — and its
    /// keys and balances — until an unrelated update happened to re-index it.
    ///
    /// Serialized against every other whole-record writer of this identity by
    /// [`Self::identity_record_lock`].
    ///
    /// The user is told with a banner; a request that reports to its own
    /// requester takes the [`IdentitySaveWarning`] from
    /// [`Self::insert_local_qualified_identity_under_lock`] instead.
    ///
    /// # Errors
    /// The mirror's own error, when a wallet-free record cannot be shown to be
    /// durable and no earlier record stands in for the proof. Also whatever
    /// the vault write or the k/v writes below return.
    ///
    pub fn insert_local_qualified_identity(
        &self,
        qualified_identity: &QualifiedIdentity,
        wallet_and_identity_id_info: &Option<(WalletSeedHash, u32)>,
    ) -> std::result::Result<(), TaskError> {
        let lock = self.identity_record_lock(qualified_identity.identity.id());
        let _guard = lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let warning = self.insert_local_qualified_identity_under_lock(
            qualified_identity,
            wallet_and_identity_id_info,
        )?;
        self.show_identity_save_warning(warning);
        Ok(())
    }

    /// Tell the GUI user about a save warning no requester carries.
    pub(crate) fn show_identity_save_warning(&self, warning: Option<IdentitySaveWarning>) {
        if let Some(warning) = warning {
            crate::ui::identity::task_feedback::show_identity_save_warning(
                self.egui_ctx(),
                &warning,
            );
        }
    }

    /// Deliberate import, including retirement of an unload marker. The caller
    /// must hold this identity's record lock across authorization and this write.
    /// Returns what the requester needs to know about a save that landed.
    pub(crate) fn insert_local_qualified_identity_under_lock(
        &self,
        qualified_identity: &QualifiedIdentity,
        wallet_and_identity_id_info: &Option<(WalletSeedHash, u32)>,
    ) -> std::result::Result<Option<IdentitySaveWarning>, TaskError> {
        // Deliberate: asking for an identity is the one act that means the user
        // changed their mind about unloading it, so this is the only place the
        // unload marker is retired. Under the same guard as the write, so a
        // discovery pass cannot observe a retired marker and a missing record.
        let kv = self.det_kv()?;
        let id = qualified_identity.identity.id();
        if !identity_is_listed(&kv, &id.to_buffer())?
            && self.is_identity_unloaded(&kv, &id.to_buffer())?
        {
            let _vote_guard = self
                .dpns_vote_operation_guard
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            super::dpns_vote_operations::cancel_removed_identity_votes(&kv, self.network, id)?;
            // Votes still waiting to be stored were reviewed before the removal
            // too, and no marker will say so once it is retired below.
            self.begin_dpns_voter_lifecycle(id);
        }
        self.clear_identity_unloaded(&kv, &id.to_buffer())?;
        self.insert_local_qualified_identity_locked(qualified_identity, wallet_and_identity_id_info)
    }

    /// The body of [`Self::insert_local_qualified_identity`], for a caller that
    /// already holds this identity's
    /// [`identity_record_lock`](Self::identity_record_lock) — the record lock is
    /// not reentrant, so a gated caller cannot go through the public method.
    fn insert_local_qualified_identity_locked(
        &self,
        qualified_identity: &QualifiedIdentity,
        wallet_and_identity_id_info: &Option<(WalletSeedHash, u32)>,
    ) -> std::result::Result<Option<IdentitySaveWarning>, TaskError> {
        let kv = self.det_kv()?;
        let mut wallet_link = match wallet_and_identity_id_info {
            Some((seed, idx)) => Some((*seed, *idx)),
            None => {
                // Masternodes and evonodes are loaded by ProTxHash and have no
                // associated HD wallet by design, so a missing wallet is normal
                // for them — only a wallet-less User identity is worth flagging.
                if qualified_identity.identity_type == IdentityType::User {
                    tracing::warn!(
                        identity_id = %qualified_identity.identity.id(),
                        alias = ?qualified_identity.alias,
                        "saving identity without wallet; this needs investigating",
                    );
                } else {
                    tracing::debug!(
                        identity_id = %qualified_identity.identity.id(),
                        alias = ?qualified_identity.alias,
                        identity_type = ?qualified_identity.identity_type,
                        "saving masternode/evonode identity without wallet (expected)",
                    );
                }
                None
            }
        };
        let identity_id = qualified_identity.identity.id();
        let id = identity_id.to_buffer();
        // Mirror first: its outcome decides what to write (see this method's
        // docs), and a refusal returns before the vault write below rather than
        // stranding placeholders no record points at. An orphan mirror left by
        // a failure of the writes below is withdrawn by the next boot's
        // reconcile.
        let mut warning = None;
        if wallet_link.is_none()
            && let Err(error) = self.mirror_identity_unowned(qualified_identity)
        {
            match self.stored_wallet_scope(&identity_id) {
                Ok(StoredWalletScope::Linked(seed, index)) => {
                    wallet_link = Some((seed, index));
                    // Logged here rather than left to the requester: a banner
                    // logs only when a frame renders it, which never happens
                    // headless (MCP/CLI) and need not happen in the GUI, where it
                    // is an evictable toast. No boot revisits this record.
                    tracing::warn!(
                        identity_id = %identity_id,
                        wallet = %hex::encode(seed),
                        error = %error,
                        "Identity kept its wallet link: the wallet store could not confirm a wallet-free row for it, so a wallet-free record would not be durable. Retry, or load the identity from the wallet that holds it."
                    );
                    warning = Some(IdentitySaveWarning::WalletLinkKept {
                        source: Arc::new(error),
                    });
                }
                // The record already claims no wallet, so this write restates
                // that claim rather than making it. Nothing is at stake in the
                // field the mirror guards, and refusing would forfeit the rest
                // of the write to repair a divergence it cannot repair. Said
                // out loud all the same — accepted, not unnoticed — because no
                // boot revisits an accepted write.
                Ok(StoredWalletScope::WalletLess) => {
                    tracing::warn!(
                        identity_id = %identity_id,
                        error = %error,
                        "Identity already recorded as belonging to no wallet; storing it again leaves that unchanged, but the wallet store still could not confirm a wallet-free row for it. Retry, or restart the application."
                    );
                    warning = Some(IdentitySaveWarning::WalletFreeUnconfirmed {
                        source: Arc::new(error),
                    });
                }
                // Nothing on file to restate, so a wallet-free record here
                // would be this method's own invention. Refuse rather than
                // persist a claim the wallet store contradicts.
                Ok(StoredWalletScope::Unestablished) => {
                    tracing::warn!(
                        identity_id = %identity_id,
                        error = %error,
                        "Identity not stored: the wallet store could not confirm a wallet-free row for it, and no earlier wallet scope is on file to stand on. Retry, or load the identity from the wallet that holds it."
                    );
                    return Err(error);
                }
                // Two storage failures, one cause worth reporting: the mirror
                // is why a wallet-free record is in question at all, so the
                // readback that also failed is logged rather than returned.
                Err(readback_error) => {
                    tracing::warn!(
                        identity_id = %identity_id,
                        error = %error,
                        readback_error = %readback_error,
                        "Identity not stored: neither the wallet store nor this identity's own record could be read. Retry, or load the identity from the wallet that holds it."
                    );
                    return Err(error);
                }
            }
        }
        let record_exists = kv
            .contains(DetScope::Identity(&id), IDENTITY_KEY)
            .map_err(identity_err)?;
        let qualified_identity =
            &with_reconciled_balance(&kv, &id, record_exists, qualified_identity)?;
        // Vault-first: move any plaintext keys into the vault before encoding, so
        // the at-rest blob carries only `InVault` placeholders. A vault-write
        // failure aborts the insert (nothing is persisted).
        let qi_bytes = encode_identity_blob_vault_first(
            &self.secret_store,
            &id,
            qualified_identity,
            self.retained_identity_import_keys(&qualified_identity.identity.id())?,
        )?;
        let (wallet_hash, wallet_index) = match wallet_link {
            Some((seed, idx)) => (Some(seed), Some(idx)),
            None => (None, None),
        };
        let stored = StoredQualifiedIdentity {
            qi_bytes,
            status: qualified_identity.status.as_u8(),
            identity_type: qualified_identity.identity_type.as_tag().to_string(),
            wallet_hash,
            wallet_index,
        };
        index_add_identity(&kv, &id)?;
        kv.put(DetScope::Identity(&id), IDENTITY_KEY, &stored)
            .map_err(identity_err)?;
        // Returned only now, because the writes above can still fail: the
        // warning reports a record on disk.
        Ok(warning)
    }

    /// Test-only: store a wallet-less sidecar without its upstream mirror,
    /// matching an install that predates unowned-identity registration.
    #[cfg(test)]
    pub(crate) fn insert_local_qualified_identity_sidecar_only(
        &self,
        qualified_identity: &QualifiedIdentity,
    ) -> std::result::Result<(), TaskError> {
        let kv = self.det_kv()?;
        let id = qualified_identity.identity.id().to_buffer();
        let qi_bytes = encode_identity_blob_vault_first(
            &self.secret_store,
            &id,
            qualified_identity,
            self.retained_identity_import_keys(&qualified_identity.identity.id())?,
        )?;
        let stored = StoredQualifiedIdentity {
            qi_bytes,
            status: qualified_identity.status.as_u8(),
            identity_type: qualified_identity.identity_type.as_tag().to_string(),
            wallet_hash: None,
            wallet_index: None,
        };
        index_add_identity(&kv, &id)?;
        kv.put(DetScope::Identity(&id), IDENTITY_KEY, &stored)
            .map_err(identity_err)
    }

    /// Mirror a wallet-less identity into the wallet store's unowned scope, so
    /// upstream has a durable record of it instead of only DET's own sidecar
    /// holding it. Every wallet-less identity is mirrored here, not only
    /// masternodes/evonodes — a `User` identity DET loaded without an owning
    /// wallet (the case the warning above flags as unexpected) takes the same
    /// path.
    ///
    /// `Ok` is the only proof [`Self::insert_local_qualified_identity`] accepts
    /// that a wallet-free record would be durable — no failure distinguishes a
    /// refused row from a lost write — so the error is passed through for that
    /// caller to report rather than reduced to a flag. The mirrored row carries
    /// none of `qualified_identity`'s public keys — see
    /// [`WalletBackend::ensure_identity_unowned`](crate::wallet_backend::WalletBackend::ensure_identity_unowned)
    /// for why.
    ///
    /// A missing mirror is retried once. Of its two indistinguishable causes
    /// only one — upstream swallowing its own persist failure — is recoverable,
    /// and each attempt rebuilds its manager from a fresh read, so the second
    /// is a real attempt rather than a re-reading of the first. A refused row
    /// costs one extra no-op; a lost write costs the caller its insert, which
    /// is the trade this retry is priced against.
    fn mirror_identity_unowned(
        &self,
        qualified_identity: &QualifiedIdentity,
    ) -> std::result::Result<(), TaskError> {
        let backend = self.wallet_backend()?;
        match backend.ensure_identity_unowned(&qualified_identity.identity) {
            Err(TaskError::UnownedIdentityMirrorMissing { .. }) => backend
                .ensure_identity_unowned(&qualified_identity.identity)
                .map(|_| ()),
            other => other.map(|_| ()),
        }
    }

    /// Update a local qualified identity in place. Wallet association
    /// (`wallet_hash` / `wallet_index`) is preserved from the existing
    /// record — pre-C7 `update_local_qualified_identity` had the same
    /// behaviour by virtue of omitting those columns from its `UPDATE`.
    ///
    /// Takes [`Self::identity_record_lock`] for the write, so a caller whose
    /// snapshot came from an earlier read cannot interleave with another
    /// writer's read-modify-write. A caller that must keep its own read and
    /// this write atomic holds that guard itself and calls
    /// [`Self::write_local_qualified_identity_locked`] instead.
    ///
    /// The write carries no block height, so a balance other than the newest
    /// one observed is replaced by that one (see `balance_watermark`). A
    /// write that changes the balance uses
    /// `edit_local_qualified_identity_observed`.
    ///
    /// TODO(platform-wallet): this writes the caller's whole snapshot, so a
    /// caller that read the record before a concurrent change (for example a
    /// key removed in Key Info) writes that change away, including keys whose
    /// vault secrets are already gone. Resolved by moving identity keys and
    /// scalar fields onto platform-wallet's `IdentityManager`: keys persist as
    /// per-key `IdentityKeysChangeSet` upserts and removals, scalars as an
    /// `IdentityChangeSet` snapshot, and every mutation goes through the one
    /// shared manager under its state lock instead of a caller's stale copy.
    /// Until then, prefer [`Self::edit_local_qualified_identity`] for new
    /// writers.
    pub fn update_local_qualified_identity(
        &self,
        qualified_identity: &QualifiedIdentity,
    ) -> std::result::Result<(), TaskError> {
        let lock = self.identity_record_lock(qualified_identity.identity.id());
        let _guard = lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.write_local_qualified_identity_locked(qualified_identity)
    }

    /// Read-modify-write one stored identity under its record guard.
    ///
    /// Re-reads the record inside [`Self::identity_record_lock`], hands the
    /// fresh copy to `edit`, and persists the result through
    /// [`Self::write_local_qualified_identity_locked`] — so the edit applies
    /// to what is on disk *now*, never to a caller's earlier snapshot, and a
    /// concurrent writer's change cannot be silently written away. Returns
    /// the persisted record for the caller to adopt in place of any clone it
    /// holds.
    ///
    /// # Errors
    ///
    /// [`TaskError::IdentityNotFoundLocally`] when nothing is stored under
    /// `identity_id` or it is off the roster (an edit never re-lists), and
    /// whatever `edit` returns — in every case nothing is persisted.
    pub fn edit_local_qualified_identity(
        &self,
        identity_id: &Identifier,
        edit: impl FnOnce(&mut QualifiedIdentity) -> std::result::Result<(), TaskError>,
    ) -> std::result::Result<QualifiedIdentity, TaskError> {
        let lock = self.identity_record_lock(*identity_id);
        let _guard = lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut fresh = self.read_listed_identity_locked(identity_id)?;
        edit(&mut fresh)?;
        self.write_local_qualified_identity_locked(&fresh)?;
        Ok(fresh)
    }

    /// The stored record of a listed identity, for an edit. The caller holds
    /// the identity's record lock.
    pub(crate) fn read_listed_identity_locked(
        &self,
        identity_id: &Identifier,
    ) -> std::result::Result<QualifiedIdentity, TaskError> {
        if !self.is_identity_listed(identity_id)? {
            return Err(TaskError::IdentityNotFoundLocally);
        }
        self.get_local_qualified_identity(identity_id)?
            .ok_or(TaskError::IdentityNotFoundLocally)
    }

    /// The write half of [`Self::update_local_qualified_identity`], for a
    /// caller that already holds this identity's
    /// [`identity_record_lock`](Self::identity_record_lock) across a wider
    /// read-modify-write span. Calling it without that guard reopens the
    /// lost-update race the guard exists to close.
    ///
    /// # Declining an unloaded identity
    ///
    /// This method creates a record when none exists — an "update" of an
    /// absent identity writes the blob and re-lists it on the roster. That is
    /// deliberate and useful for a caller repairing a missing roster entry, but
    /// it also means every update path can resurrect an identity the user
    /// unloaded, if the removal lands between that caller's read and its write.
    /// So a write for an identity that is **off the roster** and carries an
    /// unload marker is declined and reported `Ok(())`.
    ///
    /// Roster membership, not blob presence, is what decides that. They differ
    /// exactly where it matters: `purge_identity_scope` runs *after*
    /// `index_remove_identity` and is three independent writes, so a removal
    /// that stops in between leaves the identity delisted with its blob intact.
    /// A blob-presence test passes such a write straight through, and
    /// `index_add_identity` below then puts the identity back on the roster
    /// after its removal was reported complete — where the boot sweep reads
    /// that entry as proof the identity is live and spares the keys the removal
    /// existed to destroy. Roster absence is the authority that sweep already
    /// acts on; this guard asks the same question of the same source.
    ///
    /// It also settles the opposite case correctly. A marker written by a
    /// removal that failed *before* delisting belongs to an identity still on
    /// the roster, still on every screen, whose removal never happened — so
    /// the write proceeds, which is what a user retrying that identity's
    /// ordinary work expects.
    ///
    /// That is a completion, not a swallowed failure: the request was to bring
    /// the stored record up to date, there is no stored record, and a marker
    /// says the absence is what the user asked for. The requested end state —
    /// no unwanted record — is exactly what the caller gets.
    ///
    /// # Invariant this rests on
    ///
    /// **A path that should create a record retires the marker first.** Today
    /// that is [`Self::insert_local_qualified_identity`], which clears it under
    /// the same record guard as the write, and
    /// [`Self::store_discovered_identity`] for a user-requested pass. A new
    /// deliberate-insert path that skips that step will find its writes
    /// silently declined for any identity the user once unloaded.
    pub(crate) fn write_local_qualified_identity_locked(
        &self,
        qualified_identity: &QualifiedIdentity,
    ) -> std::result::Result<(), TaskError> {
        let kv = self.det_kv()?;
        let id = qualified_identity.identity.id().to_buffer();
        let scope = DetScope::Identity(&id);
        let existing: Option<StoredQualifiedIdentity> =
            kv.get(scope, IDENTITY_KEY).map_err(identity_err)?;
        if !identity_is_listed(&kv, &id)? && self.is_identity_unloaded(&kv, &id)? {
            tracing::debug!(
                identity_id = %qualified_identity.identity.id(),
                "Declined to store an identity that is off this device's roster and was unloaded from it"
            );
            return Ok(());
        }
        let (wallet_hash, wallet_index) = existing
            .as_ref()
            .map(|s| (s.wallet_hash, s.wallet_index))
            .unwrap_or((None, None));
        let qualified_identity =
            &with_reconciled_balance(&kv, &id, existing.is_some(), qualified_identity)?;
        // Vault-first: move any plaintext keys into the vault before encoding, so
        // an update never lands `Clear` / `AlwaysClear` key bytes on disk.
        let qi_bytes = encode_identity_blob_vault_first(
            &self.secret_store,
            &id,
            qualified_identity,
            self.retained_identity_import_keys(&qualified_identity.identity.id())?,
        )?;
        let stored = StoredQualifiedIdentity {
            qi_bytes,
            status: qualified_identity.status.as_u8(),
            identity_type: qualified_identity.identity_type.as_tag().to_string(),
            wallet_hash,
            wallet_index,
        };
        kv.put(scope, IDENTITY_KEY, &stored).map_err(identity_err)?;
        // Keep the enumeration index consistent even if a caller updates
        // an identity the index never learned about.
        index_add_identity(&kv, &id)
    }

    /// Update only the user-facing alias on a stored identity. Returns
    /// `Ok(())` when the identity is unknown — alias is metadata, not a
    /// load-bearing identifier.
    ///
    /// Read-modify-writes the whole blob, so it holds
    /// [`Self::identity_record_lock`] across both halves.
    pub fn set_identity_alias(
        &self,
        identifier: &Identifier,
        new_alias: Option<&str>,
    ) -> std::result::Result<(), TaskError> {
        let lock = self.identity_record_lock(*identifier);
        let _guard = lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let kv = self.det_kv()?;
        let id = identifier.to_buffer();
        let scope = DetScope::Identity(&id);
        let Some(mut stored) = kv
            .get::<StoredQualifiedIdentity>(scope, IDENTITY_KEY)
            .map_err(identity_err)?
        else {
            return Ok(());
        };
        let mut qi = decode_stored_identity(&stored.qi_bytes, self.network)?;
        qi.alias = new_alias.map(str::to_string);
        // Re-encode vault-first so an alias edit on a not-yet-migrated blob does
        // not rewrite resident plaintext keys back to disk.
        stored.qi_bytes = encode_identity_blob_vault_first(
            &self.secret_store,
            &id,
            &qi,
            self.retained_identity_import_keys(&qi.identity.id())?,
        )?;
        kv.put(scope, IDENTITY_KEY, &stored).map_err(identity_err)
    }

    /// Read the user-facing alias for a stored identity, if any.
    pub fn get_identity_alias(
        &self,
        identifier: &Identifier,
    ) -> std::result::Result<Option<String>, TaskError> {
        let kv = self.det_kv()?;
        let id = identifier.to_buffer();
        let Some(stored) = kv
            .get::<StoredQualifiedIdentity>(DetScope::Identity(&id), IDENTITY_KEY)
            .map_err(identity_err)?
        else {
            return Ok(None);
        };
        let qi = decode_stored_identity(&stored.qi_bytes, self.network)?;
        Ok(qi.alias)
    }

    /// Fetches all local qualified identities from the k/v store, then
    /// hydrates each identity's top-up history.
    ///
    /// Stops on the first corrupted identity blob and returns an error.
    /// This is intentional — identities hold private keys and balance data,
    /// so skipping a corrupted entry could cause loss of funds.
    pub fn load_local_qualified_identities(
        &self,
    ) -> std::result::Result<Vec<QualifiedIdentity>, TaskError> {
        #[cfg(feature = "testing")]
        ROSTER_LOADS.with(|loads| loads.set(loads.get() + 1));
        let wallets = self.wallet_context().wallets();
        let mut identities = self.load_identities_filtered(&wallets, |_| true)?;
        for identity in &mut identities {
            self.hydrate_top_ups(identity);
        }
        Ok(identities)
    }

    /// Load the DET-known, wallet-owned qualified identities for one wallet —
    /// every sidecar entry that carries a `wallet_index` and matches
    /// `seed_hash`. Drives the cold-boot/unlock reconcile that registers them
    /// into the upstream `IdentityManager`. Top-up history is intentionally not
    /// hydrated: the reconcile needs only the identity and its wallet index.
    pub(crate) fn load_local_qualified_identities_for_wallet(
        &self,
        seed_hash: &WalletSeedHash,
    ) -> std::result::Result<Vec<QualifiedIdentity>, TaskError> {
        let wallets = self.wallet_context().wallets();
        let target = Some(*seed_hash);
        self.load_identities_filtered(&wallets, |s| {
            s.wallet_index.is_some() && s.wallet_hash == target
        })
    }

    /// The ids of every DET-known identity that belongs to no wallet — every
    /// sidecar entry without a `wallet_hash`. Masternode/evonode nodes are
    /// the expected case, but this partitions on `wallet_hash`, not
    /// `identity_type` — **not** the same set as
    /// [`Self::load_local_masternode_identities`], which partitions on
    /// `identity_type` and can both include a wallet-owned node and exclude
    /// a wallet-less `User` identity that this method would return.
    ///
    /// Cheap by design: reads only the un-hydrated [`StoredQualifiedIdentity`]
    /// wrapper for each id in the Global enumeration index — no blob decode,
    /// no vault key migration. Drives the boot reconcile
    /// (`AppContext::reconcile_unowned_identities`), which diffs this set
    /// against what's already registered upstream and hydrates
    /// (via [`Self::get_local_qualified_identity`]) only the ids it actually
    /// needs to act on — a steady-state boot with nothing to reconcile
    /// touches neither the blob decoder nor the secret vault.
    pub(crate) fn local_wallet_less_identity_ids(
        &self,
    ) -> std::result::Result<std::collections::BTreeSet<Identifier>, TaskError> {
        let kv = self.det_kv()?;
        let ids = load_identity_index(&kv)?;
        let mut out = std::collections::BTreeSet::new();
        for id in ids {
            let Some(stored) = kv
                .get::<StoredQualifiedIdentity>(DetScope::Identity(&id), IDENTITY_KEY)
                .map_err(identity_err)?
            else {
                continue;
            };
            if stored.wallet_hash.is_none() {
                out.insert(Identifier::from(id));
            }
        }
        Ok(out)
    }

    /// The summed credit balance of each wallet's identities, as last stored.
    /// A wallet with no identities is absent.
    ///
    /// Reads and decodes every wallet-owned identity record, so call it when a
    /// screen opens or refreshes, never once per frame. One unreadable record
    /// fails the whole read: its owner may be unknown, so a partial answer
    /// would understate some wallet's total without saying which.
    pub fn identity_credits_by_wallet(
        &self,
    ) -> std::result::Result<BTreeMap<WalletSeedHash, Credits>, TaskError> {
        self.det_kv()
            .and_then(|kv| sum_identity_credits_by_wallet(&kv, self.network))
            .map_err(|error| TaskError::IdentityBalancesUnavailable {
                source: Box::new(error),
            })
    }

    /// Wallets owning at least one listed User identity — the wallets whose
    /// identities the Identities hub lists.
    ///
    /// Reads only the stored wrappers: no identity decode and no prompt-index
    /// seeding, so a screen may call it once per frame.
    pub(crate) fn wallet_seed_hashes_with_user_identities(
        &self,
    ) -> std::result::Result<std::collections::BTreeSet<WalletSeedHash>, TaskError> {
        let kv = self.det_kv()?;
        let mut owners = std::collections::BTreeSet::new();
        for id in load_identity_index(&kv)? {
            let Some(stored) = kv
                .get::<StoredQualifiedIdentity>(DetScope::Identity(&id), IDENTITY_KEY)
                .map_err(identity_err)?
            else {
                continue;
            };
            if let (Some(seed_hash), Some(_)) = (stored.wallet_hash, stored.wallet_index)
                && matches!(
                    IdentityType::from_tag(&stored.identity_type),
                    Some(IdentityType::User)
                )
            {
                owners.insert(seed_hash);
            }
        }
        Ok(owners)
    }

    /// The masternode/evonode identities for the active network — the
    /// Masternodes-page card list and the page-scoped masternode pill source.
    /// The complement of [`Self::load_local_user_identities`] over the FR-6 type
    /// boundary (`identity_type`) — a different partition from
    /// [`Self::local_wallet_less_identity_ids`] (`wallet_hash`); the two
    /// sets need not match. Filters the hydrated full load, so each card's
    /// top-up history is available (unlike the pre-decode
    /// [`Self::load_local_voting_identities`], which is un-hydrated and named
    /// for the DPNS voting flows).
    pub fn load_local_masternode_identities(
        &self,
    ) -> std::result::Result<Vec<QualifiedIdentity>, TaskError> {
        Ok(self
            .load_local_qualified_identities()?
            .into_iter()
            .filter(|qi| {
                matches!(
                    qi.identity_type,
                    IdentityType::Masternode | IdentityType::Evonode
                )
            })
            .collect())
    }

    /// Whether `id` is currently on the Global identity index — the roster
    /// every screen reads. Distinct from [`Self::get_local_qualified_identity`],
    /// which reads the per-identity blob: a [`Self::delete_local_qualified_identity`]
    /// failure can leave the blob already gone (an early `purge_identity_scope`
    /// step) while the index removal that actually delists the identity ran
    /// even earlier, so only the index membership answers "is this identity
    /// still reachable from the UI".
    pub(crate) fn is_identity_listed(
        &self,
        id: &Identifier,
    ) -> std::result::Result<bool, TaskError> {
        identity_is_listed(&self.det_kv()?, &id.to_buffer())
    }

    /// Read one stored qualified identity by id, hydrated like the list loads
    /// (status, wallet index, network, wallets, secret access). `None` when no
    /// identity with `id` is stored. Backs the load-path existence check
    /// (duplicate-ProTxHash rejection) and the in-place voter-key merge.
    /// Does not migrate keys or modify storage.
    pub fn get_local_qualified_identity(
        &self,
        id: &Identifier,
    ) -> std::result::Result<Option<QualifiedIdentity>, TaskError> {
        let kv = self.det_kv()?;
        let id_buf = id.to_buffer();
        let Some(stored) = kv
            .get::<StoredQualifiedIdentity>(DetScope::Identity(&id_buf), IDENTITY_KEY)
            .map_err(|source| TaskError::IdentityStorage { source })?
        else {
            return Ok(None);
        };
        let wallets = self.wallet_context().wallets();
        self.hydrate_stored_identity(&stored, &wallets).map(Some)
    }

    /// The encoded identity blob stored under `id`, exactly as it sits at
    /// rest. Test-only: it is how an assertion proves what a write actually
    /// landed on disk (that no plaintext key survived, or that a re-run changed
    /// nothing), which the hydrated [`QualifiedIdentity`] cannot show.
    #[cfg(test)]
    pub(crate) fn stored_identity_blob(
        &self,
        id: &Identifier,
    ) -> std::result::Result<Option<Vec<u8>>, TaskError> {
        Ok(self
            .det_kv()?
            .get::<StoredQualifiedIdentity>(DetScope::Identity(&id.to_buffer()), IDENTITY_KEY)
            .map_err(identity_err)?
            .map(|stored| stored.qi_bytes))
    }

    /// The wallet whose seed derives `identity`'s contact QR code key: the
    /// owner its stored record names, if loaded with the identity.
    ///
    /// # Errors
    ///
    /// [`TaskError::ContactQrWalletMissing`] when no owner is recorded or it
    /// is not on this device; the store's error when the record cannot be read.
    pub(crate) fn contact_qr_wallet_seed_hash(
        &self,
        identity: &QualifiedIdentity,
    ) -> std::result::Result<WalletSeedHash, TaskError> {
        self.stored_identity_wallet_link(&identity.identity.id())?
            .map(|(seed_hash, _)| seed_hash)
            .filter(|seed_hash| identity.associated_wallets.contains_key(seed_hash))
            .ok_or(TaskError::ContactQrWalletMissing)
    }

    /// The wallet link recorded for `id`, or `None` when the identity is not
    /// stored or was never linked to a wallet.
    ///
    /// This link — not [`QualifiedIdentity::associated_wallets`], which
    /// hydration fills with every loaded wallet — is what "this wallet owns
    /// this identity" means in DET. It lives beside the blob rather than inside
    /// it, so only a direct read sees it.
    pub(crate) fn stored_identity_wallet_link(
        &self,
        id: &Identifier,
    ) -> std::result::Result<Option<(WalletSeedHash, u32)>, TaskError> {
        Ok(self
            .det_kv()?
            .get::<StoredQualifiedIdentity>(DetScope::Identity(&id.to_buffer()), IDENTITY_KEY)
            .map_err(identity_err)?
            .and_then(|stored| Some((stored.wallet_hash?, stored.wallet_index?))))
    }

    /// The wallet scope `id`'s stored record already claims, as the three
    /// states [`Self::stored_identity_wallet_link`]'s `Option` collapses into
    /// two. Only [`Self::insert_local_qualified_identity`] needs them apart:
    /// "already wallet-free" is a claim it may restate unverified, while
    /// "nothing on file" is one it may not invent.
    ///
    /// A record holding a `wallet_hash` without a `wallet_index` names no
    /// position in that wallet and so cannot be kept as a link; it reads as
    /// [`StoredWalletScope::Unestablished`] rather than as wallet-free,
    /// because a `wallet_hash` is exactly what a wallet-free record must not
    /// have. No writer produces that pairing — the two fields are always set
    /// or cleared together — so this is a fail-closed reading, not a case.
    fn stored_wallet_scope(
        &self,
        id: &Identifier,
    ) -> std::result::Result<StoredWalletScope, TaskError> {
        let stored = self
            .det_kv()?
            .get::<StoredQualifiedIdentity>(DetScope::Identity(&id.to_buffer()), IDENTITY_KEY)
            .map_err(identity_err)?;
        Ok(match stored {
            Some(stored) => match (stored.wallet_hash, stored.wallet_index) {
                (Some(seed), Some(index)) => StoredWalletScope::Linked(seed, index),
                (None, _) => StoredWalletScope::WalletLess,
                (Some(_), None) => StoredWalletScope::Unestablished,
            },
            None => StoredWalletScope::Unestablished,
        })
    }

    /// Whether `id` is one of DET's wallet-less identities right now — the
    /// single-id form of [`Self::local_wallet_less_identity_ids`], and read
    /// the same way: on the enumeration index (the roster, so an id dropped
    /// from it is gone whatever its blob still says) and then on the record's
    /// `wallet_hash`.
    ///
    /// Boot reconciliation re-checks this before adding an unowned registration,
    /// so an identity that gained a wallet after the snapshot is not re-added.
    /// Reads the roster and wrapper without decoding the identity or opening keys.
    pub(crate) fn stored_identity_is_wallet_less(
        &self,
        id: &Identifier,
    ) -> std::result::Result<bool, TaskError> {
        let kv = self.det_kv()?;
        let id_buf = id.to_buffer();
        if !load_identity_index(&kv)?.contains(&id_buf) {
            return Ok(false);
        }
        Ok(kv
            .get::<StoredQualifiedIdentity>(DetScope::Identity(&id_buf), IDENTITY_KEY)
            .map_err(identity_err)?
            .is_some_and(|stored| stored.wallet_hash.is_none()))
    }

    /// Returns whether an identity blob is stored under `id` without decoding it.
    pub(crate) fn has_local_qualified_identity(
        &self,
        id: &Identifier,
    ) -> std::result::Result<bool, TaskError> {
        let kv = self.det_kv()?;
        let id_buf = id.to_buffer();
        Ok(kv
            .get::<StoredQualifiedIdentity>(DetScope::Identity(&id_buf), IDENTITY_KEY)
            .map_err(identity_err)?
            .is_some())
    }

    /// Internal: read every stored identity via the Global enumeration
    /// index, decode it, rehydrate the metadata kept outside the bincode
    /// blob, and apply `keep` as a pre-decode filter on the wrapper.
    /// Sorted by identity ID for deterministic output — mirrors the
    /// pre-C7 `ORDER BY id`.
    ///
    /// Under [`DetScope::Identity`] there is no cross-identity listing, so
    /// the index ([`IDENTITY_INDEX_KEY`]) is the roster: read the ids,
    /// then fetch each blob from its own identity scope.
    fn load_identities_filtered<F>(
        &self,
        wallets: &BTreeMap<WalletSeedHash, Arc<RwLock<Wallet>>>,
        keep: F,
    ) -> std::result::Result<Vec<QualifiedIdentity>, TaskError>
    where
        F: Fn(&StoredQualifiedIdentity) -> bool,
    {
        let kv = self.det_kv()?;
        let mut ids = load_identity_index(&kv)?;
        ids.sort_unstable();
        let mut out = Vec::with_capacity(ids.len());
        for id in &ids {
            let Some(stored) = kv
                .get::<StoredQualifiedIdentity>(DetScope::Identity(id), IDENTITY_KEY)
                .map_err(identity_err)?
            else {
                continue;
            };
            if !keep(&stored) {
                continue;
            }
            out.push(self.hydrate_stored_identity(&stored, wallets)?);
        }
        // Seed the JIT chokepoint's identity prompt-copy index (alias + hint)
        // so the sign-time prompt for an opted-in (Tier-2) identity shows the
        // right label and hint. Display-only and best-effort — the vault scheme,
        // not this index, decides whether a prompt fires.
        if let Ok(backend) = self.wallet_backend() {
            backend.seed_identity_prompt_index(&out, &ids);
        }
        Ok(out)
    }

    /// Decode and hydrate runtime fields without writing keys or metadata.
    /// Top-up history is loaded separately when needed.
    fn hydrate_stored_identity(
        &self,
        stored: &StoredQualifiedIdentity,
        wallets: &BTreeMap<WalletSeedHash, Arc<RwLock<Wallet>>>,
    ) -> std::result::Result<QualifiedIdentity, TaskError> {
        let mut qi = decode_stored_identity(&stored.qi_bytes, self.network)?;
        qi.status = IdentityStatus::from_u8(stored.status);
        qi.wallet_index = stored.wallet_index;
        qi.network = self.network;
        qi.associated_wallets = wallets.clone();
        qi.secret_access = self.wallet_backend().ok().map(|b| b.secret_access());
        qi.top_ups = BTreeMap::new();
        self.order_main_username_first(&mut qi);
        Ok(qi)
    }

    /// Populate `identity.top_ups` from the per-network wallet k/v
    /// store. A missing or unreadable entry is logged and treated as an
    /// empty map; pre-C5 SQLite data is intentionally not migrated and
    /// surfaces as empty under the "empty start" policy.
    pub(crate) fn hydrate_top_ups(&self, identity: &mut QualifiedIdentity) {
        let Ok(kv) = self.det_kv() else {
            return;
        };
        let id = identity.identity.id().to_buffer();
        match kv.get::<std::collections::BTreeMap<u32, u64>>(DetScope::Identity(&id), TOP_UPS_KEY) {
            Ok(Some(map)) => identity.top_ups = map,
            Ok(None) => {}
            Err(e) => {
                tracing::warn!(
                    identity = %identity.identity.id(),
                    error = ?e,
                    "Failed to load top-up history from wallet k/v"
                );
            }
        }
    }

    /// Persist the running top-up history for an identity into the
    /// per-network wallet k/v store. Merges — see [`save_top_ups_in`].
    pub fn save_top_ups(
        &self,
        identity_id: &Identifier,
        top_ups: &std::collections::BTreeMap<u32, u64>,
    ) -> std::result::Result<(), TaskError> {
        save_top_ups_in(&self.det_kv()?, &identity_id.to_buffer(), top_ups)
    }

    pub fn get_identity_by_id(
        &self,
        identity_id: &Identifier,
    ) -> std::result::Result<Option<QualifiedIdentity>, TaskError> {
        let Some(mut qi) = self.get_local_qualified_identity(identity_id)? else {
            return Ok(None);
        };
        self.hydrate_top_ups(&mut qi);
        Ok(Some(qi))
    }

    /// The [`SecretScope`](crate::wallet_backend::secret_prompt::SecretScope) of
    /// an existing password-protected key of `qi`, used to verify the identity's
    /// password when sealing a newly-added key, or `None` when the
    /// identity is not password-protected (the default keyless add applies).
    pub(crate) fn protected_identity_verify_scope(
        &self,
        qi: &QualifiedIdentity,
    ) -> std::result::Result<Option<crate::wallet_backend::secret_prompt::SecretScope>, TaskError>
    {
        let backend = self.wallet_backend()?;
        let id = qi.identity.id().to_buffer();
        find_protected_identity_key_scope(
            backend.secret_store(),
            &id,
            qi,
            self.retained_identity_import_keys(&qi.identity.id())?,
        )
    }

    /// Fetches every locally-stored identity whose `identity_type` is
    /// not `User` — used by the DPNS contest voting flows.
    pub fn load_local_voting_identities(
        &self,
    ) -> std::result::Result<Vec<QualifiedIdentity>, TaskError> {
        let wallets = self.wallet_context().wallets();
        self.load_identities_filtered(&wallets, |s| {
            !matches!(
                IdentityType::from_tag(&s.identity_type),
                Some(IdentityType::User)
            )
        })
    }

    /// Fetches every locally-stored identity whose `identity_type` is
    /// `User`. Top-up history is *not* loaded here — matching the
    /// pre-C7 query shape that the consumer screens depend on.
    pub fn load_local_user_identities(
        &self,
    ) -> std::result::Result<Vec<QualifiedIdentity>, TaskError> {
        let wallets = self.wallet_context().wallets();
        self.load_identities_filtered(&wallets, |s| {
            matches!(
                IdentityType::from_tag(&s.identity_type),
                Some(IdentityType::User)
            )
        })
    }

    /// Return the raw ids of every locally-stored identity, read from the
    /// Global enumeration index. Cheap — no blob decode. Used by callers
    /// (e.g. the network-clear sweep) that need to fan an operation out
    /// over each identity's [`DetScope::Identity`] scope.
    pub fn local_identity_ids(&self) -> std::result::Result<Vec<Identifier>, TaskError> {
        let kv = self.det_kv()?;
        Ok(load_identity_index(&kv)?
            .into_iter()
            .map(Identifier::from)
            .collect())
    }

    /// Remove a locally-stored identity and all of its Identity-scoped
    /// children. Returns `Ok(())` even when the identity is unknown —
    /// mirrors the pre-C7 `DELETE` which silently no-ops on missing rows.
    ///
    /// Explicitly drains the Identity scope, including its blob, top-up history
    /// and scheduled votes, before deleting vault keys. It also removes Global
    /// index entries, DashPay overlays and token preferences that upstream
    /// identity cascades cannot reach. Wallet-owned upstream rows remain intact.
    ///
    /// For a wallet-less identity this also deletes its upstream mirrored row via
    /// [`WalletBackend::remove_unowned_identity`](crate::wallet_backend::WalletBackend::remove_unowned_identity)
    /// below — so upstream stops advertising a node this device no longer
    /// has. Best-effort, and retried like registration is: a removal lost
    /// here is re-issued by the next boot's
    /// `AppContext::reconcile_unowned_identities`, which withdraws every
    /// unowned registration whose sidecar record is gone.
    ///
    /// **`Err` does not mean "nothing happened".** The Global index removal
    /// runs before the irreversible vault-key delete, so a failure can land
    /// strictly after `identifier` is already gone from every screen — a
    /// durable vault-cleanup manifest survives that and the next boot's
    /// [`Self::resume_pending_vault_cleanups`] finishes the job regardless.
    /// [`TaskError::IdentitySidecarCleanupIncomplete`] is another committed
    /// removal: the identity and its keys are gone, but optional local data
    /// remains and the retained manifest retries its cleanup at startup.
    /// User-facing callers should use
    /// [`Self::delete_local_qualified_identity_with_outcome`] when they can
    /// represent that partial success; otherwise they must distinguish this
    /// variant and use [`Self::is_identity_listed`] for other errors.
    pub fn delete_local_qualified_identity(
        &self,
        identifier: &Identifier,
    ) -> std::result::Result<(), TaskError> {
        self.delete_local_qualified_identity_with_outcome(identifier)
            .and_then(IdentitySidecarCleanup::require_complete)
    }

    /// [`Self::delete_local_qualified_identity`] for a caller that already owns
    /// [`AppContext::prepare_gate`], proved by the borrowed guard.
    pub(crate) fn delete_local_qualified_identity_gated(
        &self,
        identifier: &Identifier,
        gate: &crate::context::PrepareGateGuard<'_>,
    ) -> std::result::Result<(), TaskError> {
        self.delete_local_qualified_identity_with_outcome_gated(identifier, gate)
            .and_then(IdentitySidecarCleanup::require_complete)
    }

    /// Perform identity removal and report whether secondary local data was
    /// fully cleared after the irreversible key deletion completed.
    pub(crate) fn delete_local_qualified_identity_with_outcome(
        &self,
        identifier: &Identifier,
    ) -> std::result::Result<IdentitySidecarCleanup, TaskError> {
        let migration_guard = self
            .try_lock_prepare_gate()
            .map_err(|_| TaskError::WalletStorageNotReady)?;
        if self.migration_status().state().is_in_progress() {
            return Err(TaskError::WalletStorageNotReady);
        }
        self.delete_local_qualified_identity_with_outcome_gated(identifier, &migration_guard)
    }

    fn delete_local_qualified_identity_with_outcome_gated(
        &self,
        identifier: &Identifier,
        _gate: &crate::context::PrepareGateGuard<'_>,
    ) -> std::result::Result<IdentitySidecarCleanup, TaskError> {
        // Lock order: the storage-migration mutex above, then this identity's
        // record guard — the same order the legacy-recovery write takes.
        let lock = self.identity_record_lock(*identifier);
        let _record_guard = lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let kv = self.det_kv()?;
        let id = identifier.to_buffer();
        crate::backend_task::migration::finish_unwire::record_identity_deletion(self, id).map_err(
            |source| TaskError::IdentityDeletionMigrationRecord {
                source: Arc::new(source),
            },
        )?;
        // Ordering is a safety property. The vault delete is the only step
        // nothing can undo — Platform can re-supply the identity, but no one
        // can re-supply its keys — so it waits until the identity is
        // already unlisted and drained. Its delete set is read up front,
        // because the blob `purge_identity_scope` drops is where that set is
        // recorded. Optional sidecars are cleared after the key wipe.
        //
        // `purge_identity_scope` is itself not atomic (three independent k/v
        // writes), so a failure inside it — after its own first write has
        // already dropped the blob — would leave a retry with nothing to
        // re-derive the delete set from. The manifest below is what survives
        // that: persisted before any mutation runs, retained across every
        // error, and cleared only once every key and owner sidecar is removed.
        let vault_keys = self.pending_vault_key_placements(&kv, &id)?;
        self.persist_vault_cleanup_manifest(&kv, &id, &vault_keys)?;
        // Before delisting, so a failure between the two leaves a marker for a
        // still-listed identity — inert, since discovery only consults it when
        // storage says the identity is absent. The reverse order would leave a
        // delisted identity with no marker, which is the defect itself.
        self.mark_identity_unloaded(&kv, &id)?;
        // Identity-record guard is outermost. Hold the journal guard until the
        // roster and mirrors are gone, so neither claiming nor broadcasting
        // can race cancellation and a re-import cannot revive an old schedule.
        let _vote_guard = self
            .dpns_vote_operation_guard
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // A journal that cannot be read must not keep keys on the device. No
        // vote runs from an unreadable journal, and a re-import cancels before
        // it relists, so the cancellation is deferred: the retained manifest
        // makes startup recovery retry it.
        let vote_cancellation = super::dpns_vote_operations::cancel_removed_identity_votes(
            &kv,
            self.network,
            *identifier,
        );
        index_remove_identity(&kv, &id)?;
        self.invalidate_identity_load(*identifier);
        if let Ok(backend) = self.wallet_backend() {
            backend.secret_access().forget_identity_prompt(&id);
        }
        purge_identity_scope(&kv, &id)?;
        self.save_identity_profile_name(*identifier, None);
        let sidecar_cleanup =
            self.finish_identity_removal_cleanup(&kv, &id, vault_keys, vote_cancellation)?;
        // Mirror removal into the upstream unowned scope; wallet-owned identities are unaffected.
        if let Ok(backend) = self.wallet_backend()
            && let Err(error) = backend.remove_unowned_identity(identifier)
        {
            tracing::debug!(
                identity_id = %identifier,
                %error,
                "Deleted identity still registered with the wallet store"
            );
        }
        Ok(sidecar_cleanup)
    }

    fn finish_identity_removal_cleanup(
        &self,
        kv: &DetKv,
        id: &[u8; 32],
        vault_keys: impl IntoIterator<Item = (PrivateKeyTarget, KeyID)>,
        vote_cancellation: std::result::Result<(), TaskError>,
    ) -> std::result::Result<IdentitySidecarCleanup, TaskError> {
        let identifier = Identifier::from(*id);
        let username_cleanup = self.forget_identity_usernames(kv, &identifier);
        // Both callers hold the record lock through inventory retirement.
        // Failed re-imports can add keys after the removal manifest was saved.
        let mut vault_keys: std::collections::BTreeSet<_> = vault_keys.into_iter().collect();
        vault_keys.extend(self.retained_identity_import_keys(&identifier)?);
        crate::wallet_backend::IdentityKeyView::new(&self.secret_store, *id)
            .delete_all(vault_keys)?;
        self.forget_identity_import_keys(&identifier)?;
        // INTENTIONAL(late-owner-sidecar-writes): in-flight writers are not drained; coordinating
        // every backend task requires a wider owner-lifecycle protocol than this cleanup adds.
        let dashpay_cleanup = self
            .wallet_backend()
            .and_then(|backend| backend.dashpay_clear_owner_overlays(&identifier));
        let token_cleanup = super::contract_token_db::forget_identity_token_state(kv, &identifier);
        let mut sidecar_cleanup =
            sidecar_cleanup_outcome(dashpay_cleanup, token_cleanup, &identifier);
        if let Err(error) = username_cleanup {
            tracing::warn!(identity_id = %identifier, ?error,
                "Removed identity's username records could not be cleared; cleanup will retry");
            sidecar_cleanup = IdentitySidecarCleanup::Incomplete;
        }
        if let Err(error) = vote_cancellation {
            tracing::warn!(identity_id = %identifier, ?error,
                "Removed identity's pending votes could not be cancelled; cleanup will retry");
            sidecar_cleanup = IdentitySidecarCleanup::Incomplete;
        }
        if !sidecar_cleanup.is_incomplete() {
            clear_vault_cleanup_manifest(kv, id);
        }
        Ok(sidecar_cleanup)
    }

    /// Boot-time sweep for vault-cleanup manifests left behind by a
    /// [`Self::delete_local_qualified_identity`] call that failed after
    /// `index_remove_identity` had already run. Once an identity leaves the
    /// Global index it renders on no screen, so nothing in the UI can ever
    /// call that method again for it — the manifest, and this sweep, are the
    /// only surviving path back to orphaned vault keys and owner sidecars.
    ///
    /// Resumes a manifest only while its identity is absent from that index,
    /// re-checked fresh under that identity's record lock (see below) rather
    /// than from one snapshot read before the loop — a snapshot would miss a
    /// concurrent re-import that lists the identity again mid-sweep. A
    /// manifest whose identity is listed belongs to a removal that never
    /// reached the irreversible step, or to an identity re-imported since:
    /// either way the identity is live and the user keeps a working retry, so
    /// deleting its keys here would strand exactly the identity this ordering
    /// exists to protect. That absence is only trustworthy because every
    /// mutation of the roster is serialized ([`lock_identity_index`]) and
    /// every mutation *of this identity* is serialized against this sweep by
    /// its record lock: without the first, another identity's concurrent
    /// import could silently drop this one's entry and fake the very evidence
    /// the delete below acts on.
    ///
    /// Also re-runs `purge_identity_scope` before deleting vault keys: the
    /// manifest is persisted one step *before* that purge, so a crash between
    /// the two leaves it incomplete, and every one of its steps is a delete-
    /// if-present or list-then-conditional-prune, so re-running it against an
    /// already-purged scope is a safe no-op. DashPay and token-list cleanup
    /// then run before the manifest is retired, including when the vault keys
    /// were already deleted by an earlier attempt.
    ///
    /// Best-effort and idempotent, like every other boot reconcile
    /// ([`super::wallet_lifecycle::bootstrap`]'s unowned-identity pass): a
    /// failure on one manifest is logged and retried next boot, and never
    /// blocks the sweep from resuming every other one.
    ///
    /// Guarded by the same `prepare_gate` lock and in-progress check as
    /// [`Self::delete_local_qualified_identity`]: a storage migration can be
    /// mid-rewrite of this same Identity scope around the same boot window
    /// this sweep runs in, and the sweep's purge/vault-delete pair is not
    /// safe to interleave with that.
    pub(crate) fn resume_pending_vault_cleanups(&self) {
        let Ok(guard) = self.try_lock_prepare_gate() else {
            tracing::debug!(
                "Pending vault-cleanup sweep skipped; a storage migration is running, will retry at next boot"
            );
            return;
        };
        self.resume_pending_vault_cleanups_gated(&guard);
    }

    /// [`Self::resume_pending_vault_cleanups`] for a caller that already owns
    /// [`AppContext::prepare_gate`], proved by the borrowed guard.
    ///
    /// [`AppContext::prepare_storage`] holds the gate across the whole storage
    /// sequence, so the `try_lock` above can only fail for it — which would skip
    /// the sweep on every boot, forever, since the next boot takes the same gate
    /// at the same point. The guard parameter is proof, not decoration: it is
    /// what makes "callable only under the gate" a compile-time fact rather than
    /// a comment.
    pub(crate) fn resume_pending_vault_cleanups_gated(
        &self,
        _gate: &crate::context::PrepareGateGuard<'_>,
    ) {
        if self.migration_status().state().is_in_progress() {
            tracing::debug!(
                "Pending vault-cleanup sweep skipped; a storage migration is in progress, will retry at next boot"
            );
            return;
        }
        let kv = match self.det_kv() {
            Ok(kv) => kv,
            Err(error) => {
                tracing::debug!(
                    %error,
                    "Pending vault-cleanup sweep skipped; k/v store not ready, will retry at next boot"
                );
                return;
            }
        };
        let keys = match kv.list(DetScope::Global, Some(VAULT_CLEANUP_PENDING_PREFIX)) {
            Ok(keys) => keys,
            Err(error) => {
                tracing::warn!(
                    %error,
                    "Pending vault-cleanup sweep skipped; listing manifests failed, will retry at next boot"
                );
                return;
            }
        };
        let mut resumed = 0usize;
        for key in keys {
            let Some(id) = parse_vault_cleanup_pending_key(&key) else {
                tracing::warn!(%key, "Skipping an unparsable vault-cleanup manifest key");
                continue;
            };
            // Held through the roster re-check, the purge, the vault delete,
            // and the manifest clear — the same lock `insert_local_qualified_identity`
            // takes before ever touching this identity's k/v, so a concurrent
            // re-import cannot land between the "still listed?" check below
            // and this sweep's own writes.
            let lock = self.identity_record_lock(Identifier::from(id));
            let _record_guard = lock
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            // The manifest is persisted one step *before* `index_remove_identity`,
            // so its presence alone does not mean the removal ever happened. An
            // unreadable index cannot prove any identity is gone, so resume nothing
            // rather than guess. Read fresh, under the lock, on every iteration —
            // never hoisted above the loop — so a re-import that lands between
            // manifests is always seen.
            let listed = match load_identity_index(&kv) {
                Ok(listed) => listed,
                Err(error) => {
                    tracing::warn!(
                        %error,
                        "Pending vault-cleanup sweep skipped; the identity index is unreadable, will retry at next boot"
                    );
                    return;
                }
            };
            if listed.contains(&id) {
                tracing::debug!(
                    identity = %Identifier::from(id),
                    "Pending vault-cleanup left alone; this identity is still listed and still usable, so removing it stays the user's call"
                );
                continue;
            }
            let placements: Vec<(StoredPrivateKeyTarget, KeyID)> =
                match kv.get(DetScope::Global, &key) {
                    Ok(Some(placements)) => placements,
                    // Raced with another clear of the same manifest; nothing left to do.
                    Ok(None) => continue,
                    Err(error) => {
                        tracing::warn!(
                            identity = %Identifier::from(id),
                            %error,
                            "Pending vault-cleanup manifest unreadable, will retry at next boot"
                        );
                        continue;
                    }
                };
            let _vote_guard = self
                .dpns_vote_operation_guard
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            // As in the removal itself: an unreadable journal defers only the
            // vote cancellation, never the key deletion below.
            let vote_cancellation = super::dpns_vote_operations::cancel_removed_identity_votes(
                &kv,
                self.network,
                Identifier::from(id),
            );
            if let Err(error) = purge_identity_scope(&kv, &id) {
                tracing::warn!(
                    identity = %Identifier::from(id),
                    %error,
                    "Pending vault-cleanup deferred; scope purge incomplete, will retry at next boot"
                );
                continue;
            }
            let vault_keys = placements
                .into_iter()
                .map(|(target, key_id)| (target.into(), key_id));
            match self.finish_identity_removal_cleanup(&kv, &id, vault_keys, vote_cancellation) {
                Ok(IdentitySidecarCleanup::Complete) => resumed += 1,
                Ok(IdentitySidecarCleanup::Incomplete) => {}
                Err(error) => tracing::warn!(
                    identity = %Identifier::from(id),
                    %error,
                    "Pending vault-cleanup deferred; will retry at next boot"
                ),
            }
        }
        if resumed > 0 {
            tracing::info!(
                resumed,
                "Resumed vault-key cleanups left behind by an interrupted identity removal"
            );
        }
    }

    /// Test-only: remove `identifier` from the Global enumeration index
    /// without touching the upstream unowned scope or any other
    /// Identity-scoped data. Simulates a sidecar delete whose upstream
    /// removal never landed — e.g. a crash between
    /// [`Self::delete_local_qualified_identity`]'s sidecar drain and its
    /// [`WalletBackend::remove_unowned_identity`](crate::wallet_backend::WalletBackend::remove_unowned_identity)
    /// call, or the `wallet_backend()` guard above finding no backend wired
    /// yet.
    #[cfg(test)]
    pub(crate) fn remove_local_qualified_identity_from_index_only(
        &self,
        identifier: &Identifier,
    ) -> std::result::Result<(), TaskError> {
        let kv = self.det_kv()?;
        index_remove_identity(&kv, &identifier.to_buffer())
    }

    /// The vault placements holding `id`'s identity-key secrets, as recorded in
    /// its stored blob. Empty when the identity is not stored.
    ///
    /// Read this before anything drops the identity blob — the blob is the
    /// only record of which vault labels belong to `id`, so a delete set
    /// derived after it is gone is silently empty and strands every secret
    /// in the vault.
    fn identity_vault_key_placements(
        &self,
        kv: &DetKv,
        id: &[u8; 32],
    ) -> std::result::Result<std::collections::BTreeSet<(PrivateKeyTarget, KeyID)>, TaskError> {
        let Some(stored) = kv
            .get::<StoredQualifiedIdentity>(DetScope::Identity(id), IDENTITY_KEY)
            .map_err(identity_err)?
        else {
            return Ok(std::collections::BTreeSet::new());
        };
        Ok(decode_stored_identity(&stored.qi_bytes, self.network)?
            .private_keys
            .keys_set())
    }

    /// Union the live blob, retained import placements and interrupted-removal
    /// manifest so every key remains discoverable after the blob is gone.
    fn pending_vault_key_placements(
        &self,
        kv: &DetKv,
        id: &[u8; 32],
    ) -> std::result::Result<std::collections::BTreeSet<(PrivateKeyTarget, KeyID)>, TaskError> {
        let mut keys = self.identity_vault_key_placements(kv, id)?;
        keys.extend(self.retained_identity_import_keys(&Identifier::from(*id))?);
        let manifest: Vec<(StoredPrivateKeyTarget, KeyID)> = kv
            .get(DetScope::Global, &vault_cleanup_pending_key(id))
            .map_err(identity_err)?
            .unwrap_or_default();
        keys.extend(manifest.into_iter().map(|(t, k)| (t.into(), k)));
        Ok(keys)
    }

    /// Record that the user deliberately unloaded `id` from this device, so
    /// automatic discovery does not silently put it back.
    ///
    /// Removal destroys the identity's private keys and tells the user a backup
    /// is now the only way in. Nothing else on disk distinguishes "the user
    /// removed this" from "this was never here": the owning wallet stays
    /// loaded, and every automatic discovery pass re-derives the same identity
    /// and finds it absent. Presence of this key is the whole semantic; the
    /// stored unix timestamp is for diagnostics only.
    ///
    /// The set is never reaped except by a deliberate re-load, and that is
    /// intentional — an expiring tombstone is a resurrection with a delay. It
    /// grows by one 8-byte entry per identity the user has actually unloaded on
    /// this network, so it is bounded by user action rather than by anything
    /// automatic. A change that lets some automatic path write these would
    /// break that bound and needs to be weighed here.
    ///
    /// # Why the migration import consults this too
    ///
    /// The legacy `data.db` rows are never deleted, so the material to
    /// re-import an unloaded identity is permanent: the door does not close
    /// when the upgrade succeeds, it needs only one failed attempt at any point
    /// afterwards. `record_identity_deletion` covers most of that — a removal
    /// records its id in the migration progress set, and the retry skips it —
    /// but not all of it. That recording is a no-op once migration reports
    /// success, and the devnet wipe clears identities without touching the
    /// progress set at all, so a wipe followed by a resumed pass would hand
    /// every cleared identity back. This marker is consulted independently of
    /// migration state and of the progress key, so the guarantee does not rest
    /// on a condition the user cannot see.
    fn mark_identity_unloaded(
        &self,
        kv: &DetKv,
        id: &[u8; 32],
    ) -> std::result::Result<(), TaskError> {
        let unloaded_at = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |since_epoch| since_epoch.as_secs());
        kv.put(DetScope::Global, &identity_unloaded_key(id), &unloaded_at)
            .map_err(identity_err)
    }

    /// Whether `id` was deliberately unloaded and not deliberately re-loaded
    /// since.
    pub(super) fn is_identity_unloaded(
        &self,
        kv: &DetKv,
        id: &[u8; 32],
    ) -> std::result::Result<bool, TaskError> {
        Ok(kv
            .get::<u64>(DetScope::Global, &identity_unloaded_key(id))
            .map_err(identity_err)?
            .is_some())
    }

    /// Retire `id`'s unload marker. Called only from the deliberate insert
    /// path: asking for an identity back is the one thing that means the user
    /// changed their mind.
    fn clear_identity_unloaded(
        &self,
        kv: &DetKv,
        id: &[u8; 32],
    ) -> std::result::Result<(), TaskError> {
        kv.delete(DetScope::Global, &identity_unloaded_key(id))
            .map_err(identity_err)
    }

    /// Store an identity a discovery pass produced, refreshing the existing
    /// record when there is one.
    ///
    /// Returns `true` when the identity was stored, `false` when a
    /// [`DiscoveryIntent::Automatic`] pass was refused because the user
    /// unloaded the identity from this device. A
    /// [`DiscoveryIntent::UserRequested`] pass is the user asking for it back,
    /// so it retires the marker and stores.
    ///
    /// The whole decision — the marker read, the existing-record read whose
    /// alias is carried onto `qualified_identity`, and the write — happens
    /// under one acquisition of this identity's record lock. That is what makes
    /// the refusal hold against a discovery already in flight, whichever way it
    /// interleaves: a pass that read the record before the removal cannot write
    /// it back afterwards, because its decision is re-taken here rather than
    /// carried in from the caller.
    ///
    /// The alias and key carry-over live here for the same reason. Reading
    /// them in the caller and writing here spans an unguarded gap, so a
    /// concurrent alias edit or key save would be written away.
    pub(crate) fn store_discovered_identity(
        &self,
        qualified_identity: &mut QualifiedIdentity,
        wallet: &Option<(WalletSeedHash, u32)>,
        intent: DiscoveryIntent,
        balance_provenance: crate::model::identity_balance::BalanceProvenance,
    ) -> std::result::Result<bool, TaskError> {
        let identity_id = qualified_identity.identity.id();
        let lock = self.identity_record_lock(identity_id);
        #[cfg(test)]
        let waiting = crate::context::lock_probe::enter_wait(
            crate::context::lock_probe::LockSite::DiscoveryRecordWait,
        );
        let _record_guard = lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        #[cfg(test)]
        drop(waiting);

        let kv = self.det_kv()?;
        let id = identity_id.to_buffer();
        let was_unloaded = self.is_identity_unloaded(&kv, &id)?;
        if was_unloaded {
            if !intent.may_restore_unloaded() {
                tracing::debug!(
                    identity_id = %identity_id,
                    "Discovery left out an identity that was unloaded from this device"
                );
                return Ok(false);
            }
            tracing::info!(
                identity_id = %identity_id,
                "Loading back an identity that was unloaded from this device, because the user asked for it"
            );
            self.clear_identity_unloaded(&kv, &id)?;
        }
        let pending =
            self.adopt_balance_observation_locked(qualified_identity, balance_provenance)?;

        let existing: Option<StoredQualifiedIdentity> = kv
            .get(DetScope::Identity(&id), IDENTITY_KEY)
            .map_err(identity_err)?;
        match existing {
            // A record on file: refresh it, keeping the user's own alias, which
            // a freshly built identity never carries, and every key the
            // wallet-only rebuild did not recreate (SEC-102). A delisted
            // record that was unloaded is a removal that stopped part-way — its
            // vault keys may already be gone — so it is replaced, not merged.
            // Delisted without the marker, no removal ran: its keys are live.
            Some(stored) => {
                let stored = decode_stored_identity(&stored.qi_bytes, self.network)?;
                qualified_identity.alias = stored.alias;
                if !was_unloaded || identity_is_listed(&kv, &id)? {
                    qualified_identity
                        .private_keys
                        .retain_local_keys_from(stored.private_keys);
                }
                // The merge carries the stored record's keys; on a partially
                // protected record that includes resident plaintext the guard
                // refuses to save keyless. The user asked for no change, so
                // say what blocks the refresh rather than the change wording.
                self.write_local_qualified_identity_locked(qualified_identity)
                    .map_err(|error| match error {
                        TaskError::IdentityKeyProtectionDowngrade => {
                            TaskError::IdentityRefreshBlockedByPartialProtection { identity_id }
                        }
                        other => other,
                    })?;
            }
            None => {
                let warning =
                    self.insert_local_qualified_identity_locked(qualified_identity, wallet)?;
                self.show_identity_save_warning(warning);
            }
        }
        self.seed_balance_watermark_locked(pending)?;
        Ok(true)
    }

    /// Persist `keys` as the durable vault-cleanup manifest for `id`, so a
    /// failure anywhere between this call and the manifest clear in
    /// [`clear_vault_cleanup_manifest`] leaves a record a retry can recover from.
    fn persist_vault_cleanup_manifest(
        &self,
        kv: &DetKv,
        id: &[u8; 32],
        keys: &std::collections::BTreeSet<(PrivateKeyTarget, KeyID)>,
    ) -> std::result::Result<(), TaskError> {
        let stored: Vec<(StoredPrivateKeyTarget, KeyID)> =
            keys.iter().cloned().map(|(t, k)| (t.into(), k)).collect();
        kv.put(DetScope::Global, &vault_cleanup_pending_key(id), &stored)
            .map_err(identity_err)
    }

    /// Delete every identity-key raw secret for `id` from the vault.
    /// Idempotent when the identity or an individual vault label is absent.
    fn clear_identity_vault_keys(
        &self,
        kv: &DetKv,
        id: &[u8; 32],
    ) -> std::result::Result<(), TaskError> {
        let placements = self.pending_vault_key_placements(kv, id)?;
        crate::wallet_backend::IdentityKeyView::new(&self.secret_store, *id)
            .delete_all(placements)?;
        self.forget_identity_import_keys(&Identifier::from(*id))
    }

    /// Delete the vault secrets filed at `placements` for `identity_id`, leaving
    /// the identity's other keys in place.
    ///
    /// The per-key counterpart of the whole-identity sweep
    /// [`Self::clear_identity_vault_keys`], for a caller dropping this device's
    /// copy of a single key. Call it *before* the placement leaves the stored
    /// key map: that map is where the sweep reads its delete set, so a secret
    /// orphaned by an earlier map eviction is reachable by nothing afterwards.
    ///
    /// Idempotent — a placement whose vault label is already absent is not an
    /// error, so a caller need not know whether the key was vault-backed.
    pub fn delete_identity_key_secrets(
        &self,
        identity_id: &Identifier,
        placements: impl IntoIterator<Item = (PrivateKeyTarget, KeyID)>,
    ) -> std::result::Result<(), TaskError> {
        crate::wallet_backend::IdentityKeyView::new(&self.secret_store, identity_id.to_buffer())
            .delete_all(placements)
    }

    /// Devnet-only sweep: drop every locally-stored identity for the
    /// current network. Matches the pre-C7
    /// `delete_all_local_qualified_identities_in_devnet` guard — no-op on
    /// non-devnet networks.
    ///
    /// Holds [`lock_identity_index`] across the whole wipe, the read and the
    /// index delete alike: an import that landed in between would have its
    /// roster entry dropped by the delete while its blob and vault keys
    /// survived — the unlisted-but-live shape the cleanup sweep destroys keys
    /// over.
    pub fn delete_all_local_qualified_identities_in_devnet(
        &self,
    ) -> std::result::Result<(), TaskError> {
        if self.network != Network::Devnet {
            return Ok(());
        }
        let kv = self.det_kv()?;
        let _index_guard = lock_identity_index();
        let ids = load_identity_index(&kv)?;
        for id in &ids {
            self.clear_identity_vault_keys(&kv, id)?;
            purge_identity_scope(&kv, id)?;
            // The same unload the per-identity removal records: this destroys
            // the same keys, and the wallets stay loaded, so without it the
            // next discovery pass restores everything the wipe just cleared.
            self.mark_identity_unloaded(&kv, id)?;
        }
        kv.delete(DetScope::Global, IDENTITY_INDEX_KEY)
            .map_err(identity_err)
    }

    /// Persist the user-chosen identity ordering at `det:identity_order:v1`.
    /// Overwrites the previous list — matches pre-C7 semantics.
    pub fn save_identity_order(
        &self,
        all_ids: Vec<Identifier>,
    ) -> std::result::Result<(), TaskError> {
        let kv = self.det_kv()?;
        let payload: Vec<[u8; 32]> = all_ids.iter().map(Identifier::to_buffer).collect();
        kv.put(DetScope::Global, IDENTITY_ORDER_KEY, &payload)
            .map_err(identity_err)
    }

    /// Load the user-chosen identity ordering, dropping any references
    /// that no longer point at a stored identity.
    pub fn load_identity_order(&self) -> std::result::Result<Vec<Identifier>, TaskError> {
        let kv = self.det_kv()?;
        let Some(payload): Option<Vec<[u8; 32]>> = kv
            .get(DetScope::Global, IDENTITY_ORDER_KEY)
            .map_err(identity_err)?
        else {
            return Ok(Vec::new());
        };
        let mut kept = Vec::with_capacity(payload.len());
        let mut needs_rewrite = false;
        for buf in payload {
            let exists = kv
                .get::<StoredQualifiedIdentity>(DetScope::Identity(&buf), IDENTITY_KEY)
                .map_err(identity_err)?
                .is_some();
            if exists {
                kept.push(Identifier::from(buf));
            } else {
                needs_rewrite = true;
            }
        }
        if needs_rewrite {
            let payload: Vec<[u8; 32]> = kept.iter().map(Identifier::to_buffer).collect();
            kv.put(DetScope::Global, IDENTITY_ORDER_KEY, &payload)
                .map_err(identity_err)?;
        }
        Ok(kept)
    }

    /// Fetches the local identities from the k/v store and maps them to their DPNS names.
    pub fn local_dpns_names(
        &self,
    ) -> std::result::Result<Vec<(Identifier, DPNSNameInfo)>, TaskError> {
        let wallets = self.wallet_context().wallets();
        let qualified_identities = self.load_identities_filtered(&wallets, |_| true)?;

        // Map each identity's DPNS names to (Identifier, DPNSNameInfo) tuples
        let dpns_names = qualified_identities
            .iter()
            .flat_map(|qualified_identity| {
                qualified_identity.dpns_names.iter().map(|dpns_name_info| {
                    (
                        qualified_identity.identity.id(),
                        DPNSNameInfo {
                            name: dpns_name_info.name.clone(),
                            acquired_at: dpns_name_info.acquired_at,
                        },
                    )
                })
            })
            .collect::<Vec<(Identifier, DPNSNameInfo)>>();

        Ok(dpns_names)
    }
}

/// Test-only staging fixtures for the identity-removal paths.
///
/// Lives outside `mod tests` so `backend_task::identity::remove_identity` can
/// stage the same on-disk shape this module's own tests do — the classifier it
/// owns reads exactly the state written here, and had no way to reach it while
/// these fixtures were private to this file's test module.
#[cfg(test)]
pub(crate) mod test_staging {
    use super::*;
    use crate::model::qualified_identity::encrypted_key_storage::{
        KeyStorage, PrivateKeyData, WalletDerivationPath,
    };
    use crate::model::qualified_identity::qualified_identity_public_key::QualifiedIdentityPublicKey;
    use crate::model::qualified_identity::{IdentityStatus, IdentityType, PrivateKeyTarget};
    use crate::wallet_backend::IdentityKeyView;
    use dash_sdk::dpp::identity::Identity;
    use dash_sdk::dpp::identity::identity_public_key::accessors::v0::IdentityPublicKeyGettersV0;
    use dash_sdk::dpp::key_wallet::bip32::DerivationPath;
    use dash_sdk::dpp::version::PlatformVersion;
    use dash_sdk::platform::IdentityPublicKey;

    /// An offline `AppContext` over a throwaway data dir, plus the very vault it
    /// was built on so a test can probe what the context wrote.
    pub(crate) async fn ctx_with_vault() -> (
        Arc<AppContext>,
        Arc<platform_wallet_storage::secrets::SecretStore>,
        tempfile::TempDir,
    ) {
        ctx_with_vault_on(Network::Testnet).await
    }

    /// [`ctx_with_vault`] on a caller-chosen network, for the devnet-only
    /// sweep, which no-ops everywhere else.
    pub(crate) async fn ctx_with_vault_on(
        network: Network,
    ) -> (
        Arc<AppContext>,
        Arc<platform_wallet_storage::secrets::SecretStore>,
        tempfile::TempDir,
    ) {
        use crate::app_dir::ensure_env_file;
        use crate::context::connection_status::ConnectionStatus;
        use crate::database::test_helpers::create_database_at_path;
        use crate::utils::tasks::TaskManager;

        let temp_dir = tempfile::tempdir().expect("tempdir");
        let data_dir = temp_dir.path().to_path_buf();
        ensure_env_file(&data_dir).expect("write .env");
        let db = Arc::new(create_database_at_path(&data_dir.join("data.db")).expect("db"));
        let app_kv = AppContext::open_app_kv(&data_dir).expect("app kv");
        let secret_store = AppContext::open_secret_store(&data_dir).expect("secret store");
        let ctx = AppContext::new(
            data_dir,
            network,
            db,
            Arc::new(TaskManager::new()),
            Arc::new(ConnectionStatus::new()),
            egui::Context::default(),
            app_kv,
            Arc::clone(&secret_store),
            crate::model::user_role::UserRoleCell::default(),
        )
        .expect("offline AppContext::new");
        (ctx, secret_store, temp_dir)
    }

    /// A `QualifiedIdentity` carrying one `Clear` (HIGH), one `AlwaysClear`
    /// (MEDIUM), and one `AtWalletDerivationPath` key, under the default
    /// (all-zero) identity id.
    pub(crate) fn qi_with_plaintext_and_derived(
        secret_high: [u8; 32],
        secret_medium: [u8; 32],
    ) -> QualifiedIdentity {
        qi_with_plaintext_and_derived_at(Identifier::default(), secret_high, secret_medium)
    }

    /// [`qi_with_plaintext_and_derived`] under a caller-chosen identity id, for
    /// the fixtures that stage two related identities at once.
    pub(crate) fn qi_with_plaintext_and_derived_at(
        identity_id: Identifier,
        secret_high: [u8; 32],
        secret_medium: [u8; 32],
    ) -> QualifiedIdentity {
        let pv = PlatformVersion::latest();
        let mut ks = KeyStorage::default();
        let high = IdentityPublicKey::random_key(1, Some(1), pv);
        ks.insert_at(
            (PrivateKeyTarget::PrivateKeyOnMainIdentity, high.id()),
            (
                QualifiedIdentityPublicKey::from(high),
                PrivateKeyData::Clear(secret_high),
            ),
        );
        let medium = IdentityPublicKey::random_key(2, Some(2), pv);
        ks.insert_at(
            (PrivateKeyTarget::PrivateKeyOnMainIdentity, medium.id()),
            (
                QualifiedIdentityPublicKey::from(medium),
                PrivateKeyData::AlwaysClear(secret_medium),
            ),
        );
        let derived = IdentityPublicKey::random_key(3, Some(3), pv);
        ks.insert_at(
            (PrivateKeyTarget::PrivateKeyOnMainIdentity, derived.id()),
            (
                QualifiedIdentityPublicKey::from(derived),
                PrivateKeyData::AtWalletDerivationPath(WalletDerivationPath {
                    wallet_seed_hash: [0x07; 32],
                    derivation_path: DerivationPath::from(vec![]),
                }),
            ),
        );
        let identity = Identity::create_basic_identity(identity_id, pv).expect("basic identity");
        QualifiedIdentity {
            identity,
            associated_voter_identity: None,
            associated_operator_identity: None,
            associated_owner_key_id: None,
            identity_type: IdentityType::User,
            alias: None,
            private_keys: ks,
            dpns_names: vec![],
            associated_wallets: BTreeMap::new(),
            secret_access: None,
            wallet_index: None,
            top_ups: BTreeMap::new(),
            status: IdentityStatus::Active,
            network: Network::Testnet,
        }
    }

    /// A stored identity whose legacy keys have been explicitly migrated
    /// into the vault — the state a real delete runs against. Holds the temp dir
    /// and the event receiver so neither is dropped while the test runs.
    pub(crate) struct StagedIdentity {
        pub(crate) ctx: Arc<AppContext>,
        pub(crate) store: Arc<platform_wallet_storage::secrets::SecretStore>,
        pub(crate) id: Identifier,
        /// The associated voter identity, staged alongside `id` and named by
        /// its record. `None` unless the fixture staged a voter twin.
        pub(crate) voter_id: Option<Identifier>,
        _dir: tempfile::TempDir,
        _events: tokio::sync::mpsc::Receiver<crate::backend_task::TaskResult>,
    }

    /// The two vault placements [`qi_with_plaintext_and_derived_at`] leaves
    /// behind once startup has migrated its plaintext keys.
    const STAGED_PLACEMENTS: [(PrivateKeyTarget, dash_sdk::dpp::identity::KeyID); 2] = [
        (PrivateKeyTarget::PrivateKeyOnMainIdentity, 1),
        (PrivateKeyTarget::PrivateKeyOnMainIdentity, 2),
    ];

    /// An offline context with its wallet backend wired — `det_kv()` is only
    /// reachable once it is.
    pub(crate) async fn staged_context() -> (
        Arc<AppContext>,
        Arc<platform_wallet_storage::secrets::SecretStore>,
        tempfile::TempDir,
        tokio::sync::mpsc::Receiver<crate::backend_task::TaskResult>,
    ) {
        staged_context_on(Network::Testnet).await
    }

    async fn staged_context_on(
        network: Network,
    ) -> (
        Arc<AppContext>,
        Arc<platform_wallet_storage::secrets::SecretStore>,
        tempfile::TempDir,
        tokio::sync::mpsc::Receiver<crate::backend_task::TaskResult>,
    ) {
        staged_context_with_prompt(network, None).await
    }

    /// [`staged_context_on`] with a secret-prompt host installed *before* the
    /// wallet backend is built, which is the only point at which the prompt is
    /// read into the `SecretAccess` chokepoint — so a test that needs a
    /// password-protected identity has to pass it here rather than install it
    /// afterwards.
    async fn staged_context_with_prompt(
        network: Network,
        prompt: Option<Arc<dyn crate::wallet_backend::secret_prompt::SecretPrompt>>,
    ) -> (
        Arc<AppContext>,
        Arc<platform_wallet_storage::secrets::SecretStore>,
        tempfile::TempDir,
        tokio::sync::mpsc::Receiver<crate::backend_task::TaskResult>,
    ) {
        let (ctx, store, dir) = ctx_with_vault_on(network).await;
        if let Some(prompt) = prompt {
            ctx.install_secret_prompt(prompt);
        }
        let (tx, events) = tokio::sync::mpsc::channel::<crate::backend_task::TaskResult>(32);
        ctx.ensure_wallet_backend(crate::utils::egui_mpsc::SenderAsync::new(
            tx,
            ctx.egui_ctx().clone(),
        ))
        .await
        .expect("wire the wallet backend offline");
        (ctx, store, dir, events)
    }

    /// Stage a legacy blob and explicitly migrate its keys before testing removal.
    fn stage_identity_record(
        ctx: &Arc<AppContext>,
        store: &Arc<platform_wallet_storage::secrets::SecretStore>,
        qi: &QualifiedIdentity,
    ) {
        let id = qi.identity.id();
        let id_buf = id.to_buffer();
        let kv = ctx.det_kv().expect("identity kv");
        kv.put(
            DetScope::Identity(&id_buf),
            IDENTITY_KEY,
            &StoredQualifiedIdentity {
                qi_bytes: qi.to_bytes(),
                status: qi.status.as_u8(),
                identity_type: qi.identity_type.as_tag().to_string(),
                wallet_hash: None,
                wallet_index: None,
            },
        )
        .expect("stage the identity blob");
        index_add_identity(&kv, &id_buf).expect("index the identity");
        ctx.migrate_local_identity_keys_to_vault()
            .expect("migrate staged keys explicitly");

        let view = IdentityKeyView::new(store, id_buf);
        for (target, key_id) in STAGED_PLACEMENTS {
            assert!(
                view.get(&target, key_id).unwrap().is_some(),
                "precondition: key {key_id} must be in the vault before the delete"
            );
        }
    }

    /// One staged identity with no voter twin.
    pub(crate) async fn stage_identity_with_vaulted_keys(
        high: [u8; 32],
        medium: [u8; 32],
    ) -> StagedIdentity {
        stage_identity_with_vaulted_keys_on(Network::Testnet, high, medium).await
    }

    /// [`stage_identity_with_vaulted_keys`] on a caller-chosen network.
    pub(crate) async fn stage_identity_with_vaulted_keys_on(
        network: Network,
        high: [u8; 32],
        medium: [u8; 32],
    ) -> StagedIdentity {
        stage_identity_with_vaulted_keys_using_prompt(network, None, high, medium).await
    }

    /// [`stage_identity_with_vaulted_keys_on`] with a secret-prompt host, for a
    /// test that has to seal or unseal a password-protected identity key.
    pub(crate) async fn stage_identity_with_vaulted_keys_using_prompt(
        network: Network,
        prompt: Option<Arc<dyn crate::wallet_backend::secret_prompt::SecretPrompt>>,
        high: [u8; 32],
        medium: [u8; 32],
    ) -> StagedIdentity {
        let (ctx, store, dir, events) = staged_context_with_prompt(network, prompt).await;
        let qi = qi_with_plaintext_and_derived(high, medium);
        stage_identity_record(&ctx, &store, &qi);
        StagedIdentity {
            ctx,
            store,
            id: qi.identity.id(),
            voter_id: None,
            _dir: dir,
            _events: events,
        }
    }

    /// Drop `id` from the roster and keep its blob, with no unload marker:
    /// the state an insert that stopped before its roster add leaves behind.
    pub(crate) fn unlist_identity(ctx: &AppContext, id: &Identifier) {
        index_remove_identity(&ctx.det_kv().expect("identity kv"), &id.to_buffer())
            .expect("remove from the roster");
    }

    /// The top-up history stored for `id`, whether or not it is listed.
    pub(crate) fn stored_top_ups(ctx: &AppContext, id: &Identifier) -> Option<BTreeMap<u32, u64>> {
        ctx.det_kv()
            .expect("identity kv")
            .get(DetScope::Identity(&id.to_buffer()), TOP_UPS_KEY)
            .expect("read the top-up history")
    }

    /// Fail the next save of a top-up history.
    pub(crate) fn fail_next_top_up_save(ctx: &Arc<AppContext>) {
        let store = ctx.det_kv().unwrap().failing_store();
        store.fail_next_puts_containing(TOP_UPS_KEY, 1);
        ctx.set_det_kv_override_for_test(DetKv::from_store(store));
    }

    /// Fail the top-up deletion after the identity has been delisted and its blob deleted.
    pub(crate) fn fail_removals_after_delisting(ctx: &Arc<AppContext>) {
        let store = ctx.det_kv().unwrap().failing_store();
        store.fail_next_deletes_containing(TOP_UPS_KEY, 1);
        ctx.set_det_kv_override_for_test(DetKv::from_store(store));
    }

    /// Break `identity_id`'s vault-cleanup manifest slot, so its next
    /// `delete_local_qualified_identity` fails while reading the delete set —
    /// before any mutation, and before the identity is delisted. The reachable
    /// shape of a removal that never happened and can still be retried.
    pub(crate) fn fail_removal_before_delisting(ctx: &Arc<AppContext>, identity_id: &Identifier) {
        ctx.det_kv()
            .expect("identity kv")
            .put(
                DetScope::Global,
                &vault_cleanup_pending_key(&identity_id.to_buffer()),
                &"not a cleanup manifest".to_string(),
            )
            .expect("corrupt the vault-cleanup manifest");
    }

    /// An evonode identity whose record names a separate voter identity, with
    /// both staged and both holding vaulted keys — the shape
    /// `AppContext::remove_identity` walks when one removal has to delete two
    /// identities.
    pub(crate) async fn stage_identity_with_voter_twin(
        high: [u8; 32],
        medium: [u8; 32],
    ) -> StagedIdentity {
        let (ctx, store, dir, events) = staged_context().await;

        let voter = qi_with_plaintext_and_derived_at(Identifier::from([0x2A; 32]), high, medium);
        stage_identity_record(&ctx, &store, &voter);

        let mut primary =
            qi_with_plaintext_and_derived_at(Identifier::from([0x1B; 32]), high, medium);
        primary.identity_type = IdentityType::Evonode;
        primary.associated_voter_identity = Some((
            voter.identity.clone(),
            IdentityPublicKey::random_key(4, Some(4), PlatformVersion::latest()),
        ));
        stage_identity_record(&ctx, &store, &primary);

        StagedIdentity {
            ctx,
            store,
            id: primary.identity.id(),
            voter_id: Some(voter.identity.id()),
            _dir: dir,
            _events: events,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::test_staging::*;
    use super::*;
    use crate::context::lock_probe::{LockProbe, LockSite};
    use crate::model::dpns_voting::{
        DpnsVoteOperation, DpnsVoteTarget, DpnsVoteTargetKey, DpnsVoteTargetStatus, VoteTiming,
    };
    use crate::wallet_backend::kv_test_support::{FailingKv, InMemoryKv, RendezvousKv};
    use DetKv;
    use std::sync::Arc;

    /// Hammer the roster lock from a thread attached to no probe, for as long
    /// as the returned handle lives.
    ///
    /// The busy neighbour, made explicit rather than left to whatever else the
    /// suite happens to be running: the roster lock is process-wide and shared
    /// with every other test, so a fixture that counts *all* of its waiters
    /// can be released by traffic its own test never created. Running that
    /// traffic on purpose turns "does the probe ignore strangers" from a hope
    /// about scheduling into a condition of the test.
    struct NoisyNeighbour {
        stop: Arc<std::sync::atomic::AtomicBool>,
        handle: Option<std::thread::JoinHandle<()>>,
    }

    impl NoisyNeighbour {
        fn spawn() -> Self {
            let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let stop_flag = Arc::clone(&stop);
            // Its own store, so it contends on the roster lock without ever
            // entering the rendezvous the test under way is using.
            let handle = std::thread::spawn(move || {
                let kv = empty_kv();
                let mut n = 0u8;
                while !stop_flag.load(std::sync::atomic::Ordering::SeqCst) {
                    let _ = index_add_identity(&kv, &id(n));
                    let _ = index_remove_identity(&kv, &id(n));
                    n = n.wrapping_add(1);
                }
            });
            Self {
                stop,
                handle: Some(handle),
            }
        }
    }

    impl Drop for NoisyNeighbour {
        fn drop(&mut self) {
            self.stop.store(true, std::sync::atomic::Ordering::SeqCst);
            if let Some(handle) = self.handle.take() {
                let _ = handle.join();
            }
        }
    }

    fn rendezvous_kv() -> (Arc<RendezvousKv>, DetKv) {
        let store = Arc::new(RendezvousKv::default());
        let kv = DetKv::from_store(store.clone());
        (store, kv)
    }

    fn empty_kv() -> DetKv {
        DetKv::from_store(Arc::new(InMemoryKv::default()))
    }

    #[test]
    fn sidecar_cleanup_outcome_reports_any_failed_family() {
        assert_eq!(
            sidecar_cleanup_outcome(Ok(()), Ok(()), &Identifier::default()),
            IdentitySidecarCleanup::Complete
        );
        assert_eq!(
            sidecar_cleanup_outcome(
                Err(TaskError::WalletStorageNotReady),
                Ok(()),
                &Identifier::default(),
            ),
            IdentitySidecarCleanup::Incomplete
        );
        assert_eq!(
            sidecar_cleanup_outcome(
                Ok(()),
                Err(TaskError::WalletStorageNotReady),
                &Identifier::default(),
            ),
            IdentitySidecarCleanup::Incomplete
        );
        assert!(
            matches!(
                IdentitySidecarCleanup::Incomplete.require_complete(),
                Err(TaskError::IdentitySidecarCleanupIncomplete)
            ),
            "unit-result removal callers must not report incomplete sidecar cleanup as success"
        );
        assert!(IdentitySidecarCleanup::Complete.require_complete().is_ok());
    }

    fn id(b: u8) -> [u8; 32] {
        [b; 32]
    }

    fn scheduled_operation(
        voter_id: Identifier,
        poll: u8,
        contested_name: &str,
        status: DpnsVoteTargetStatus,
    ) -> DpnsVoteOperation {
        let mut operation = AppContext::new_dpns_vote_operation(vec![DpnsVoteTarget {
            key: DpnsVoteTargetKey {
                network: Network::Testnet,
                voter_id,
                vote_poll_id: Identifier::from([poll; 32]),
            },
            voter_alias: None,
            contested_name: contested_name.to_owned(),
            requested_choice: ResourceVoteChoice::Lock,
            current_choice: None,
            timing: VoteTiming::Scheduled(42),
        }]);
        operation.targets[0].status = status;
        operation
    }

    /// Minimal stored-identity blob carrying a synthetic `qi_bytes`
    /// payload and the chosen type label. Avoids constructing a full
    /// `QualifiedIdentity` (which needs an SDK identity) for storage-layer
    /// tests.
    fn stored(identity_type: &str) -> StoredQualifiedIdentity {
        StoredQualifiedIdentity {
            qi_bytes: vec![0xAB; 16],
            status: 0,
            identity_type: identity_type.to_string(),
            wallet_hash: None,
            wallet_index: None,
        }
    }

    fn put_identity(kv: &DetKv, id: &[u8; 32], identity_type: &str) {
        kv.put(DetScope::Identity(id), IDENTITY_KEY, &stored(identity_type))
            .unwrap();
        index_add_identity(kv, id).unwrap();
    }

    /// Store a real identity blob holding `credits`, owned by `wallet` or by
    /// no wallet.
    fn put_identity_with_credits(kv: &DetKv, id: u8, wallet: Option<[u8; 32]>, credits: u64) {
        use dash_sdk::dpp::identity::accessors::IdentitySettersV0;
        let mut qi = crate::context::test_support::bare_user_identity(
            Identifier::from([id; 32]),
            Network::Testnet,
        );
        qi.identity.set_balance(credits);
        let stored = StoredQualifiedIdentity {
            qi_bytes: qi.to_bytes(),
            status: 0,
            identity_type: "User".to_string(),
            wallet_hash: wallet,
            wallet_index: wallet.map(|_| u32::from(id)),
        };
        kv.put(DetScope::Identity(&[id; 32]), IDENTITY_KEY, &stored)
            .unwrap();
        index_add_identity(kv, &[id; 32]).unwrap();
    }

    #[test]
    fn identity_credits_are_summed_per_owning_wallet() {
        let kv = empty_kv();
        let (wallet_a, wallet_b) = ([0xA1; 32], [0xB2; 32]);
        put_identity_with_credits(&kv, 1, Some(wallet_a), 1_500);
        put_identity_with_credits(&kv, 2, Some(wallet_a), 2_500);
        put_identity_with_credits(&kv, 3, Some(wallet_b), 700);
        put_identity_with_credits(&kv, 4, None, 999);

        let totals = sum_identity_credits_by_wallet(&kv, Network::Testnet).unwrap();

        assert_eq!(
            totals,
            BTreeMap::from([(wallet_a, 4_000), (wallet_b, 700)]),
            "a wallet-less identity belongs to no wallet's total"
        );
    }

    #[test]
    fn identity_credits_of_an_unreadable_record_fail_the_read() {
        let kv = empty_kv();
        kv.put(
            DetScope::Identity(&id(7)),
            IDENTITY_KEY,
            &StoredQualifiedIdentity {
                wallet_hash: Some([0xA1; 32]),
                wallet_index: Some(0),
                ..stored("User")
            },
        )
        .unwrap();
        index_add_identity(&kv, &id(7)).unwrap();

        assert!(sum_identity_credits_by_wallet(&kv, Network::Testnet).is_err());
    }

    fn app_context_over(kv: DetKv) -> (Arc<AppContext>, tempfile::TempDir) {
        let dir = tempfile::tempdir().expect("temp dir");
        let ctx = crate::context::test_support::test_app_context(dir.path());
        ctx.set_det_kv_override_for_test(kv);
        (ctx, dir)
    }

    #[test]
    fn identity_credits_by_wallet_returns_each_wallets_sum() {
        let kv = empty_kv();
        put_identity_with_credits(&kv, 1, Some([0xA1; 32]), 1_500);
        put_identity_with_credits(&kv, 2, Some([0xA1; 32]), 500);
        let (ctx, _dir) = app_context_over(kv);

        assert_eq!(
            ctx.identity_credits_by_wallet().expect("readable store"),
            BTreeMap::from([([0xA1; 32], 2_000)])
        );
    }

    /// One unreadable record fails the whole read. A record that cannot be
    /// read may belong to any wallet, so a partial answer would understate
    /// some wallet's total without saying which.
    #[test]
    fn identity_credits_by_wallet_reports_an_unreadable_record_instead_of_a_partial_sum() {
        let kv = empty_kv();
        put_identity_with_credits(&kv, 1, Some([0xB2; 32]), 700);
        kv.put(
            DetScope::Identity(&id(7)),
            IDENTITY_KEY,
            &StoredQualifiedIdentity {
                wallet_hash: Some([0xA1; 32]),
                wallet_index: Some(0),
                ..stored("User")
            },
        )
        .unwrap();
        index_add_identity(&kv, &id(7)).unwrap();
        let (ctx, _dir) = app_context_over(kv);

        let error = ctx
            .identity_credits_by_wallet()
            .expect_err("an unreadable record must not read as no identities");

        assert!(matches!(
            &error,
            TaskError::IdentityBalancesUnavailable { source }
                if matches!(**source, TaskError::IdentityEncoding { .. })
        ));
    }

    #[test]
    fn wallets_with_user_identities_lists_only_owners_of_a_user_identity() {
        let kv = empty_kv();
        let (user_owner, node_owner, unindexed) = ([0xA1; 32], [0xB2; 32], [0xC3; 32]);
        let put = |byte: u8, stored: StoredQualifiedIdentity| {
            kv.put(DetScope::Identity(&id(byte)), IDENTITY_KEY, &stored)
                .unwrap();
            index_add_identity(&kv, &id(byte)).unwrap();
        };
        put(
            1,
            StoredQualifiedIdentity {
                wallet_hash: Some(user_owner),
                wallet_index: Some(0),
                ..stored("User")
            },
        );
        put(
            2,
            StoredQualifiedIdentity {
                wallet_hash: Some(node_owner),
                wallet_index: Some(0),
                ..stored("Masternode")
            },
        );
        put(3, stored("User"));
        put(
            4,
            StoredQualifiedIdentity {
                wallet_hash: Some(unindexed),
                ..stored("User")
            },
        );
        // A record still on disk but dropped from the roster is not listed.
        kv.put(
            DetScope::Identity(&id(5)),
            IDENTITY_KEY,
            &StoredQualifiedIdentity {
                wallet_hash: Some([0xD4; 32]),
                wallet_index: Some(0),
                ..stored("User")
            },
        )
        .unwrap();
        let (ctx, _dir) = app_context_over(kv);

        assert_eq!(
            ctx.wallet_seed_hashes_with_user_identities()
                .expect("readable store"),
            std::collections::BTreeSet::from([user_owner])
        );
    }

    #[test]
    fn identity_credits_by_wallet_reports_a_storage_failure() {
        let store = Arc::new(FailingKv::default());
        store.fail_all_reads(true);
        let (ctx, _dir) = app_context_over(DetKv::from_store(store));

        let error = ctx
            .identity_credits_by_wallet()
            .expect_err("a failed read must not read as no identities");

        assert!(matches!(
            &error,
            TaskError::IdentityBalancesUnavailable { source }
                if matches!(**source, TaskError::IdentityStorage { .. })
        ));
    }

    // ---------------------------------------------------------------
    // SEC: the redacting Debug must never print the private-key blob.
    // ---------------------------------------------------------------

    #[test]
    fn stored_identity_debug_redacts_qi_bytes() {
        let qi_bytes = crate::test_support::keys::seed().to_vec();
        let forms = crate::test_support::keys::rendered_forms(&qi_bytes);
        let s = StoredQualifiedIdentity {
            qi_bytes,
            status: 1,
            identity_type: "User".to_string(),
            wallet_hash: Some([9u8; 32]),
            wallet_index: Some(3),
        };
        let dbg = format!("{s:?}");
        assert!(dbg.contains("[redacted]"), "expected redaction: {dbg}");
        assert!(dbg.contains("qi_bytes_len"), "expected length field: {dbg}");
        for form in forms {
            assert!(!dbg.contains(&form), "leaked qi bytes: {dbg}");
        }
    }

    // ---------------------------------------------------------------
    // Identity blob: Identity-scoped round-trip + index enumeration.
    // ---------------------------------------------------------------

    #[test]
    fn identity_blob_round_trips_in_identity_scope() {
        let kv = empty_kv();
        let a = id(1);
        put_identity(&kv, &a, "User");
        let got: StoredQualifiedIdentity = kv
            .get(DetScope::Identity(&a), IDENTITY_KEY)
            .unwrap()
            .unwrap();
        assert_eq!(got.identity_type, "User");
        // The fixed slot is invisible from the Global scope.
        assert!(
            kv.get::<StoredQualifiedIdentity>(DetScope::Global, IDENTITY_KEY)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn distinct_identities_do_not_alias_in_identity_scope() {
        let kv = empty_kv();
        let a = id(1);
        let b = id(2);
        put_identity(&kv, &a, "User");
        put_identity(&kv, &b, "Masternode");
        let got_a: StoredQualifiedIdentity = kv
            .get(DetScope::Identity(&a), IDENTITY_KEY)
            .unwrap()
            .unwrap();
        let got_b: StoredQualifiedIdentity = kv
            .get(DetScope::Identity(&b), IDENTITY_KEY)
            .unwrap()
            .unwrap();
        assert_eq!(got_a.identity_type, "User");
        assert_eq!(got_b.identity_type, "Masternode");
    }

    #[test]
    fn identity_index_enumerates_all_identities() {
        let kv = empty_kv();
        put_identity(&kv, &id(1), "User");
        put_identity(&kv, &id(2), "User");
        put_identity(&kv, &id(3), "Masternode");
        let mut index = load_identity_index(&kv).unwrap();
        index.sort_unstable();
        assert_eq!(index, vec![id(1), id(2), id(3)]);
    }

    #[test]
    fn identity_index_add_is_idempotent() {
        let kv = empty_kv();
        index_add_identity(&kv, &id(1)).unwrap();
        index_add_identity(&kv, &id(1)).unwrap();
        assert_eq!(load_identity_index(&kv).unwrap(), vec![id(1)]);
    }

    #[test]
    fn identity_index_remove_drops_only_the_target() {
        let kv = empty_kv();
        index_add_identity(&kv, &id(1)).unwrap();
        index_add_identity(&kv, &id(2)).unwrap();
        index_remove_identity(&kv, &id(1)).unwrap();
        assert_eq!(load_identity_index(&kv).unwrap(), vec![id(2)]);
        // Removing an absent id is a no-op.
        index_remove_identity(&kv, &id(9)).unwrap();
        assert_eq!(load_identity_index(&kv).unwrap(), vec![id(2)]);
    }

    /// A roster whose entries can be lost is a roster that authorizes an
    /// irreversible delete on false evidence: `resume_pending_vault_cleanups`
    /// reads "absent from the index" as proof an identity was removed and
    /// destroys its vault keys. The index is a single blob rewritten
    /// wholesale, so listing two identities at once is a read-modify-write
    /// race — and the entry that loses it belongs to an identity that is
    /// live, listed everywhere else, and about to lose its private keys on
    /// the next boot. Every mutation of the key must be serialized.
    ///
    /// The rendezvous store makes that failure certain rather than likely:
    /// both adds are released only once both hold the pre-add roster, so
    /// unserialized code loses an entry on every run, on every runner.
    #[test]
    fn concurrently_listing_two_identities_keeps_both_on_the_roster() {
        let _neighbour = NoisyNeighbour::spawn();
        let (store, kv) = rendezvous_kv();
        let probe = LockProbe::new();
        let watched = probe.clone();
        store.arm(2, move || watched.count(LockSite::RosterWait));

        std::thread::scope(|scope| {
            scope.spawn(|| {
                let _attached = probe.attach();
                index_add_identity(&kv, &id(1)).expect("list the re-imported identity")
            });
            scope.spawn(|| {
                let _attached = probe.attach();
                index_add_identity(&kv, &id(2)).expect("list the imported identity")
            });
        });

        let mut listed = load_identity_index(&kv).unwrap();
        listed.sort_unstable();
        assert_eq!(
            listed,
            vec![id(1), id(2)],
            "neither identity may lose its roster entry to the other's write"
        );
    }

    /// The same race in its mixed form, which corrupts the roster in both
    /// directions at once: the removal can be undone (a delisted identity
    /// reappears on screen with its keys already deleted) or the addition can
    /// be dropped (a live identity is handed to the cleanup sweep). Only one
    /// of the two writes survives unless they are serialized.
    #[test]
    fn a_concurrent_listing_and_delisting_both_take_effect() {
        let (store, kv) = rendezvous_kv();
        index_add_identity(&kv, &id(1)).unwrap();
        index_add_identity(&kv, &id(2)).unwrap();
        // Armed only now: the two seeding writes above are sequential, and an
        // armed read waits for a peer that would never come.
        let probe = LockProbe::new();
        let watched = probe.clone();
        store.arm(2, move || watched.count(LockSite::RosterWait));
        let _neighbour = NoisyNeighbour::spawn();

        std::thread::scope(|scope| {
            scope.spawn(|| {
                let _attached = probe.attach();
                index_remove_identity(&kv, &id(1)).expect("delist the removed identity")
            });
            scope.spawn(|| {
                let _attached = probe.attach();
                index_add_identity(&kv, &id(3)).expect("list the imported identity")
            });
        });

        let mut listed = load_identity_index(&kv).unwrap();
        listed.sort_unstable();
        assert_eq!(
            listed,
            vec![id(2), id(3)],
            "the removal must not resurrect the delisted identity, and the \
             import must not vanish from the roster"
        );
    }

    // ---------------------------------------------------------------
    // StoredPrivateKeyTarget: wire encoding is positional, not named.
    // ---------------------------------------------------------------

    /// `DetKv` encodes with `bincode::serde::encode_to_vec`, which is
    /// positional — a variant's wire identity is its declaration order, not
    /// its name. This pins today's order so a future reorder or removal
    /// fails loudly here instead of silently re-labelling every
    /// already-persisted vault-cleanup manifest entry to the wrong key
    /// target. A new variant appended at the end is fine and needs no
    /// update; an insertion, removal, or reordering must update this test
    /// deliberately, with a migration plan for existing manifests.
    #[test]
    fn stored_private_key_target_wire_order_is_pinned() {
        for (variant, expected_index) in [
            (StoredPrivateKeyTarget::Main, 0u32),
            (StoredPrivateKeyTarget::Voter, 1u32),
            (StoredPrivateKeyTarget::Operator, 2u32),
        ] {
            let encoded =
                bincode::serde::encode_to_vec(variant, bincode::config::standard()).unwrap();
            // bincode's derive/serde-adapter encodes a unit-only enum's
            // discriminant as a `u32` varint prefix, with no payload after
            // it for a fieldless variant — decode that prefix directly
            // rather than asserting on raw bytes, which would be brittle
            // to bincode's own varint format.
            let (decoded_index, _): (u32, usize) =
                bincode::serde::decode_from_slice(&encoded, bincode::config::standard()).unwrap();
            assert_eq!(
                decoded_index, expected_index,
                "{variant:?} must encode at wire position {expected_index}"
            );
        }
    }

    // ---------------------------------------------------------------
    // Identity-type tag: writer and filter share one stable mapping.
    // ---------------------------------------------------------------

    #[test]
    fn identity_type_tag_round_trips_writer_to_filter() {
        // The writer stores `as_tag()`; the load filters classify via
        // `from_tag()`. They must agree for every variant, independent of the
        // derived `Debug` representation.
        for ty in [
            IdentityType::User,
            IdentityType::Masternode,
            IdentityType::Evonode,
        ] {
            assert_eq!(IdentityType::from_tag(ty.as_tag()), Some(ty));
        }
        // Tags are fixed string constants, not the `Debug` output.
        assert_eq!(IdentityType::User.as_tag(), "User");
        assert_eq!(IdentityType::Masternode.as_tag(), "Masternode");
        assert_eq!(IdentityType::Evonode.as_tag(), "Evonode");
        // The user / non-user split the load filters depend on. An unknown tag
        // decodes to `None`, which the filters treat as non-user (voting) —
        // preserving the pre-tag string-compare behaviour.
        assert_eq!(IdentityType::from_tag("Bogus"), None);
    }

    // ---------------------------------------------------------------
    // Top-ups: Identity-scoped round-trip.
    // ---------------------------------------------------------------

    #[test]
    fn top_ups_round_trip_in_identity_scope() {
        let kv = empty_kv();
        let a = id(1);
        let mut map = std::collections::BTreeMap::new();
        map.insert(0u32, 100u64);
        map.insert(1u32, 250u64);
        kv.put(DetScope::Identity(&a), TOP_UPS_KEY, &map).unwrap();
        let got: std::collections::BTreeMap<u32, u64> = kv
            .get(DetScope::Identity(&a), TOP_UPS_KEY)
            .unwrap()
            .unwrap();
        assert_eq!(got, map);
    }

    /// A legacy import carries only the entries it found in `data.db`. It must
    /// union them into whatever the user has recorded since — a top-up made
    /// between two migration passes is real money moved, and a replacing write
    /// would erase its record.
    #[test]
    fn save_top_ups_merges_into_the_stored_history() {
        let kv = empty_kv();
        let a = id(1);

        // The user tops up in the new build; the entry lands at index 1.
        save_top_ups_in(&kv, &a, &std::collections::BTreeMap::from([(1u32, 250u64)])).unwrap();
        // A late migration pass replays the legacy history, which knows only index 0.
        save_top_ups_in(&kv, &a, &std::collections::BTreeMap::from([(0u32, 100u64)])).unwrap();

        let got: std::collections::BTreeMap<u32, u64> = kv
            .get(DetScope::Identity(&a), TOP_UPS_KEY)
            .unwrap()
            .unwrap();
        assert_eq!(
            got,
            std::collections::BTreeMap::from([(0u32, 100u64), (1u32, 250u64)]),
            "the entry recorded between the passes must survive the import",
        );
    }

    /// On a colliding index the caller's value wins: the top-up flow writes the
    /// amount it just confirmed on-chain, which is fresher than any stored copy.
    #[test]
    fn save_top_ups_incoming_value_wins_on_a_colliding_index() {
        let kv = empty_kv();
        let a = id(1);

        save_top_ups_in(&kv, &a, &std::collections::BTreeMap::from([(0u32, 100u64)])).unwrap();
        save_top_ups_in(&kv, &a, &std::collections::BTreeMap::from([(0u32, 999u64)])).unwrap();

        let got: std::collections::BTreeMap<u32, u64> = kv
            .get(DetScope::Identity(&a), TOP_UPS_KEY)
            .unwrap()
            .unwrap();
        assert_eq!(got, std::collections::BTreeMap::from([(0u32, 999u64)]));
    }

    // ---------------------------------------------------------------
    // Cleanup: purge drains the whole Identity scope.
    // ---------------------------------------------------------------

    #[test]
    fn purge_identity_scope_drains_blob_and_top_ups() {
        let kv = empty_kv();
        let a = id(1);
        put_identity(&kv, &a, "Masternode");
        kv.put(
            DetScope::Identity(&a),
            TOP_UPS_KEY,
            &BTreeMap::from([(0u32, 5u64)]),
        )
        .unwrap();
        purge_identity_scope(&kv, &a).unwrap();
        assert!(!kv.contains(DetScope::Identity(&a), IDENTITY_KEY).unwrap());
        assert!(!kv.contains(DetScope::Identity(&a), TOP_UPS_KEY).unwrap());
    }

    #[test]
    fn identity_blob_is_isolated_from_a_different_identity_scope() {
        let kv = empty_kv();
        let a = id(1);
        let b = id(2);
        put_identity(&kv, &a, "User");
        assert!(
            kv.get::<StoredQualifiedIdentity>(DetScope::Identity(&b), IDENTITY_KEY)
                .unwrap()
                .is_none(),
            "identity b must not see identity a's blob"
        );
    }

    // ---------------------------------------------------------------
    // F43: a wrong-length voter id surfaces a typed variant carrying the
    // upstream error as a `#[source]`, not a stringified detail.
    // ---------------------------------------------------------------

    // ---------------------------------------------------------------
    // F63: the index is written before the blob, so a reader tolerates a
    // dangling index entry rather than hiding a written identity.
    // ---------------------------------------------------------------

    #[test]
    fn dangling_index_entry_without_blob_is_skipped_by_readers() {
        let kv = empty_kv();
        let present = id(1);
        let dangling = id(2);
        put_identity(&kv, &present, "User");
        // Simulate the post-`index_add_identity`, pre-blob-write window.
        index_add_identity(&kv, &dangling).unwrap();

        // The enumeration index lists both ids...
        let mut listed = load_identity_index(&kv).unwrap();
        listed.sort_unstable();
        assert_eq!(listed, vec![present, dangling]);

        // ...but a blob read for the dangling id finds nothing, which the
        // load paths treat as "skip" (they `continue` on a missing blob).
        assert!(
            kv.get::<StoredQualifiedIdentity>(DetScope::Identity(&dangling), IDENTITY_KEY)
                .unwrap()
                .is_none(),
            "a dangling index entry must not resolve to a blob"
        );
    }

    // ---------------------------------------------------------------
    // Identity-key vault migration + deletion (funds-safety).
    // ---------------------------------------------------------------

    use crate::model::qualified_identity::encrypted_key_storage::{KeyStorage, PrivateKeyData};
    use crate::model::qualified_identity::qualified_identity_public_key::QualifiedIdentityPublicKey;
    use crate::model::qualified_identity::{IdentityType, PrivateKeyTarget};
    use crate::wallet_backend::IdentityKeyView;
    use dash_sdk::dpp::identity::Identity;
    use dash_sdk::dpp::identity::identity_public_key::accessors::v0::IdentityPublicKeyGettersV0;
    use dash_sdk::dpp::version::PlatformVersion;
    use dash_sdk::platform::{Identifier, IdentityPublicKey};

    fn fresh_vault(dir: &std::path::Path) -> Arc<platform_wallet_storage::secrets::SecretStore> {
        let path = dir.join("secrets.pwsvault");
        Arc::new(crate::wallet_backend::single_key::open_secret_store(&path).expect("open vault"))
    }

    /// Startup migration — `migrate_keystore_to_vault` content-detects Clear/AlwaysClear,
    /// stores them in the vault FIRST, then rewrites the blob to InVault.
    /// Asserts: vault-first (the raw bytes are present), the wallet-derived key
    /// is untouched, zero plaintext remains, and the persist closure ran AFTER
    /// the vault holds the keys.
    #[test]
    fn qa_002_migrate_keystore_to_vault_vault_first_then_blob() {
        let dir = tempfile::tempdir().unwrap();
        let store = fresh_vault(dir.path());
        let id = id(0x11);
        let high = crate::test_support::keys::secret_bytes();
        let medium = crate::test_support::keys::secret_bytes();
        let mut qi = qi_with_plaintext_and_derived(high, medium);

        let view = IdentityKeyView::new(&store, id);
        let mut persisted = false;
        let outcome = migrate_keystore_to_vault(&store, &id, &mut qi, [], |migrated| {
            // Vault-FIRST: by the time persist runs, the raw keys are stored.
            assert!(
                view.get(&PrivateKeyTarget::PrivateKeyOnMainIdentity, 1)
                    .unwrap()
                    .is_some(),
                "vault must hold the keys before the blob is rewritten"
            );
            // And the in-memory blob being persisted is already InVault-only.
            assert!(
                migrated.private_keys.values().all(|(_, d)| !matches!(
                    d,
                    PrivateKeyData::Clear(_) | PrivateKeyData::AlwaysClear(_)
                )),
                "persisted blob must carry no plaintext"
            );
            persisted = true;
            Ok(())
        });

        assert_eq!(outcome.unwrap(), KeystoreMigration::Migrated(2));
        assert!(persisted, "persist closure ran");
        // Both plaintext keys are in the vault and equal the originals.
        assert_eq!(
            *view
                .get(&PrivateKeyTarget::PrivateKeyOnMainIdentity, 1)
                .unwrap()
                .unwrap(),
            high
        );
        assert_eq!(
            *view
                .get(&PrivateKeyTarget::PrivateKeyOnMainIdentity, 2)
                .unwrap()
                .unwrap(),
            medium
        );
        // The wallet-derived key (key_id 3) was never plaintext → not stored.
        assert!(
            view.get(&PrivateKeyTarget::PrivateKeyOnMainIdentity, 3)
                .unwrap()
                .is_none(),
            "AtWalletDerivationPath key must be untouched (not vaulted)"
        );
        // KeyStorage now has zero Clear/AlwaysClear; the derived key remains.
        let mut derived = 0;
        for (_, d) in qi.private_keys.values() {
            match d {
                PrivateKeyData::Clear(_) | PrivateKeyData::AlwaysClear(_) => {
                    panic!("plaintext survived migration")
                }
                PrivateKeyData::AtWalletDerivationPath(_) => derived += 1,
                _ => {}
            }
        }
        assert_eq!(derived, 1, "wallet-derived key preserved");

        // Idempotent: a second run finds nothing to migrate.
        assert_eq!(
            migrate_keystore_to_vault(&store, &id, &mut qi, [], |_| Ok(())).unwrap(),
            KeystoreMigration::Nothing
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn identity_migration_write_failures_keep_preparation_retryable() {
        use crate::wallet_backend::secret_seam::write_fault_test_support::WriteFault;
        use std::sync::atomic::Ordering;
        let secret_aa = crate::test_support::keys::secret_bytes();
        let secret_bb = crate::test_support::keys::secret_bytes();

        for fail_vault in [true, false] {
            let staged = stage_identity_with_vaulted_keys(secret_aa, secret_bb).await;
            let ctx = &staged.ctx;
            let qi = qi_with_plaintext_and_derived(secret_aa, secret_bb);
            let kv = ctx.det_kv().unwrap();
            let id = staged.id.to_buffer();
            let mut stored: StoredQualifiedIdentity = kv
                .get(DetScope::Identity(&id), IDENTITY_KEY)
                .unwrap()
                .unwrap();
            stored.qi_bytes = qi.to_bytes();
            kv.put(DetScope::Identity(&id), IDENTITY_KEY, &stored)
                .unwrap();
            let conn =
                rusqlite::Connection::open(ctx.data_dir().join("det-testnet.sqlite")).unwrap();
            let fault = if fail_vault {
                Some(WriteFault::arm(1))
            } else {
                conn.execute_batch("CREATE TRIGGER fail_migration BEFORE INSERT ON meta_identity WHEN NEW.key = 'det:identity:v1' BEGIN SELECT RAISE(FAIL, 'injected migration write failure'); END;").unwrap();
                None
            };
            let (tx, _rx) = tokio::sync::mpsc::channel(32);
            let sender = crate::utils::egui_mpsc::SenderAsync::new(tx, ctx.egui_ctx().clone());
            assert!(
                ctx.prepare_storage(sender.clone()).await.is_err(),
                "failed migration must fail preparation (vault={fail_vault})"
            );
            assert!(!ctx.storage_prepared.load(Ordering::Acquire));
            assert_eq!(
                ctx.stored_identity_blob(&staged.id).unwrap().unwrap(),
                stored.qi_bytes
            );
            drop(fault);
            if !fail_vault {
                conn.execute_batch("DROP TRIGGER fail_migration").unwrap();
            }
            ctx.prepare_storage(sender)
                .await
                .expect("retry migration after storage recovers");
            assert!(ctx.storage_prepared.load(Ordering::Acquire));
            assert!(
                !ctx.get_local_qualified_identity(&staged.id)
                    .unwrap()
                    .unwrap()
                    .private_keys
                    .has_plaintext_for_vault()
            );
            ctx.wallet_backend().unwrap().shutdown().await;
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn identity_migration_skips_corrupt_blob_and_migrates_healthy_record() {
        let secret_aa = crate::test_support::keys::secret_bytes();
        let secret_bb = crate::test_support::keys::secret_bytes();
        let staged = stage_identity_with_vaulted_keys(secret_aa, secret_bb).await;
        let ctx = &staged.ctx;
        let kv = ctx.det_kv().unwrap();
        let id = staged.id.to_buffer();
        let mut stored: StoredQualifiedIdentity = kv
            .get(DetScope::Identity(&id), IDENTITY_KEY)
            .unwrap()
            .unwrap();
        stored.qi_bytes = qi_with_plaintext_and_derived(secret_aa, secret_bb).to_bytes();
        kv.put(DetScope::Identity(&id), IDENTITY_KEY, &stored)
            .unwrap();
        let corrupt_id = [0xFE; 32];
        stored.qi_bytes = vec![0xFF];
        kv.put(DetScope::Identity(&corrupt_id), IDENTITY_KEY, &stored)
            .unwrap();
        kv.put(DetScope::Global, IDENTITY_INDEX_KEY, &vec![corrupt_id, id])
            .unwrap();
        let (tx, _rx) = tokio::sync::mpsc::channel(32);
        ctx.prepare_storage(crate::utils::egui_mpsc::SenderAsync::new(
            tx,
            ctx.egui_ctx().clone(),
        ))
        .await
        .expect("one corrupt blob must not block healthy records");
        assert!(
            !ctx.get_local_qualified_identity(&staged.id)
                .unwrap()
                .unwrap()
                .private_keys
                .has_plaintext_for_vault()
        );
        assert_eq!(
            ctx.stored_identity_blob(&Identifier::from(corrupt_id))
                .unwrap()
                .unwrap(),
            vec![0xFF]
        );
        ctx.wallet_backend().unwrap().shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn identity_migration_skips_corrupt_wrapper_and_migrates_healthy_record() {
        let secret_aa = crate::test_support::keys::secret_bytes();
        let secret_bb = crate::test_support::keys::secret_bytes();
        let staged = stage_identity_with_vaulted_keys(secret_aa, secret_bb).await;
        let ctx = &staged.ctx;
        let kv = ctx.det_kv().unwrap();
        let id = staged.id.to_buffer();
        let mut stored: StoredQualifiedIdentity = kv
            .get(DetScope::Identity(&id), IDENTITY_KEY)
            .unwrap()
            .unwrap();
        stored.qi_bytes = qi_with_plaintext_and_derived(secret_aa, secret_bb).to_bytes();
        kv.put(DetScope::Identity(&id), IDENTITY_KEY, &stored)
            .unwrap();
        let corrupt_id = [0xFE; 32];
        kv.put(DetScope::Identity(&corrupt_id), IDENTITY_KEY, &1u8)
            .unwrap();
        kv.put(DetScope::Global, IDENTITY_INDEX_KEY, &vec![corrupt_id, id])
            .unwrap();
        let (tx, _rx) = tokio::sync::mpsc::channel(32);
        ctx.prepare_storage(crate::utils::egui_mpsc::SenderAsync::new(
            tx,
            ctx.egui_ctx().clone(),
        ))
        .await
        .expect("one corrupt wrapper must not block healthy records");
        assert!(
            !ctx.get_local_qualified_identity(&staged.id)
                .unwrap()
                .unwrap()
                .private_keys
                .has_plaintext_for_vault()
        );
        assert_eq!(
            kv.get::<u8>(DetScope::Identity(&corrupt_id), IDENTITY_KEY)
                .unwrap(),
            Some(1)
        );
        ctx.wallet_backend().unwrap().shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn identity_reads_are_pure_and_storage_preparation_migrates_legacy_keys() {
        use crate::app_dir::ensure_env_file;
        use crate::backend_task::TaskResult;
        use crate::context::connection_status::ConnectionStatus;
        use crate::database::test_helpers::create_database_at_path;
        use crate::utils::egui_mpsc::SenderAsync;
        use crate::utils::tasks::TaskManager;

        // Offline wired AppContext (no network I/O) so `secret_store` is a real,
        // writable vault for the explicit startup migration.
        let temp_dir = tempfile::tempdir().expect("tempdir");
        let data_dir = temp_dir.path().to_path_buf();
        ensure_env_file(&data_dir).expect("write .env");
        let db = Arc::new(create_database_at_path(&data_dir.join("data.db")).expect("db"));
        let app_kv = AppContext::open_app_kv(&data_dir).expect("app kv");
        let secret_store = AppContext::open_secret_store(&data_dir).expect("secret store");
        let ctx = AppContext::new(
            data_dir,
            Network::Testnet,
            db,
            Arc::new(TaskManager::new()),
            Arc::new(ConnectionStatus::new()),
            egui::Context::default(),
            app_kv,
            secret_store,
            crate::model::user_role::UserRoleCell::default(),
        )
        .expect("offline testnet AppContext::new");
        let (tx, _rx) = tokio::sync::mpsc::channel::<TaskResult>(32);
        let sender = SenderAsync::new(tx, ctx.egui_ctx().clone());
        ctx.ensure_wallet_backend(sender.clone())
            .await
            .expect("wire wallet backend offline");

        // Stage a LEGACY blob: resident Clear/AlwaysClear keys written WITHOUT
        // the vault-first encode (bypassing `insert_local_qualified_identity`).
        let high = crate::test_support::keys::secret_bytes();
        let medium = crate::test_support::keys::secret_bytes();
        let qi = qi_with_plaintext_and_derived(high, medium);
        let identity_id = qi.identity.id();
        let id_buf = identity_id.to_buffer();
        let kv = ctx.det_kv().expect("identity kv");
        kv.put(
            DetScope::Identity(&id_buf),
            IDENTITY_KEY,
            &StoredQualifiedIdentity {
                qi_bytes: qi.to_bytes(),
                status: qi.status.as_u8(),
                identity_type: qi.identity_type.as_tag().to_string(),
                wallet_hash: None,
                wallet_index: None,
            },
        )
        .expect("stage legacy blob");
        index_add_identity(&kv, &id_buf).expect("index legacy identity");

        // Precondition: the vault holds nothing yet for this identity.
        let store = ctx.secret_store();
        let view = IdentityKeyView::new(&store, id_buf);
        assert!(
            view.get(&PrivateKeyTarget::PrivateKeyOnMainIdentity, 1)
                .unwrap()
                .is_none(),
            "vault must be empty before storage preparation"
        );

        let before = ctx.stored_identity_blob(&identity_id).unwrap();
        let fault =
            crate::wallet_backend::secret_seam::write_fault_test_support::WriteFault::arm(0);
        for loaded in [
            ctx.get_local_qualified_identity(&identity_id)
                .unwrap()
                .unwrap(),
            ctx.get_identity_by_id(&identity_id).unwrap().unwrap(),
            ctx.load_local_qualified_identities().unwrap().remove(0),
        ] {
            assert!(loaded.private_keys.has_plaintext_for_vault());
        }
        assert_eq!(ctx.stored_identity_blob(&identity_id).unwrap(), before);
        assert!(fault.schemes().is_empty(), "reads must not write secrets");
        drop(fault);
        assert!(
            view.get(&PrivateKeyTarget::PrivateKeyOnMainIdentity, 1)
                .unwrap()
                .is_none()
        );

        ctx.prepare_storage(sender)
            .await
            .expect("explicit startup migration");
        let loaded = ctx
            .get_identity_by_id(&identity_id)
            .expect("load identity")
            .expect("identity present");
        assert!(
            !loaded.private_keys.has_plaintext_for_vault(),
            "returned identity must carry no resident plaintext after migration"
        );

        // The plaintext keys now live in the vault as raw bytes.
        assert_eq!(
            *view
                .get(&PrivateKeyTarget::PrivateKeyOnMainIdentity, 1)
                .unwrap()
                .expect("Clear key migrated to vault"),
            high
        );
        assert_eq!(
            *view
                .get(&PrivateKeyTarget::PrivateKeyOnMainIdentity, 2)
                .unwrap()
                .expect("AlwaysClear key migrated to vault"),
            medium
        );

        // The persisted blob was rewritten to InVault placeholders — a re-read
        // no longer re-exposes resident plaintext.
        let raw: StoredQualifiedIdentity = kv
            .get(DetScope::Identity(&id_buf), IDENTITY_KEY)
            .unwrap()
            .expect("blob present");
        let redecoded =
            decode_stored_identity(&raw.qi_bytes, Network::Testnet).expect("decode rewritten blob");
        assert!(
            !redecoded.private_keys.has_plaintext_for_vault(),
            "rewritten blob must carry only InVault placeholders"
        );

        if let Ok(backend) = ctx.wallet_backend() {
            backend.shutdown().await;
        }
    }

    /// Helper: a QI with one `InVault` key (key_id 1, sealed
    /// Tier-2 in the vault by the caller) and one freshly-added `Clear` key
    /// (key_id 2) — i.e. a new key added to a password-protected identity.
    fn qi_invault_plus_new_clear() -> (QualifiedIdentity, dash_sdk::dpp::identity::KeyID) {
        let pv = PlatformVersion::latest();
        let mut ks = KeyStorage::default();
        let existing = IdentityPublicKey::random_key(1, Some(1), pv);
        ks.insert_at(
            (PrivateKeyTarget::PrivateKeyOnMainIdentity, existing.id()),
            (
                QualifiedIdentityPublicKey::from(existing),
                PrivateKeyData::InVault,
            ),
        );
        let added = IdentityPublicKey::random_key(2, Some(2), pv);
        let added_id = added.id();
        ks.insert_at(
            (PrivateKeyTarget::PrivateKeyOnMainIdentity, added_id),
            (
                QualifiedIdentityPublicKey::from(added),
                PrivateKeyData::Clear(crate::test_support::keys::secret_bytes()),
            ),
        );
        let identity =
            Identity::create_basic_identity(Identifier::default(), pv).expect("basic identity");
        let qi = QualifiedIdentity {
            identity,
            associated_voter_identity: None,
            associated_operator_identity: None,
            associated_owner_key_id: None,
            identity_type: IdentityType::User,
            alias: None,
            private_keys: ks,
            dpns_names: vec![],
            associated_wallets: BTreeMap::new(),
            secret_access: None,
            wallet_index: None,
            top_ups: BTreeMap::new(),
            status: IdentityStatus::Active,
            network: Network::Testnet,
        };
        (qi, added_id)
    }

    /// The at-rest encode path REFUSES to write a new keyless
    /// key onto a password-protected identity (a silent-plaintext leak). The
    /// encode fails closed and the new key lands NOWHERE — not keyless, not
    /// Tier-2.
    #[test]
    fn encode_refuses_keyless_key_on_protected_identity() {
        use crate::wallet_backend::secret_seam::SecretScheme;
        use platform_wallet_storage::secrets::SecretString;

        let dir = tempfile::tempdir().unwrap();
        let store = fresh_vault(dir.path());
        let id = id(0x71);
        let (qi, added_id) = qi_invault_plus_new_clear();
        // Seal the existing key Tier-2 so the identity is password-protected.
        IdentityKeyView::new(&store, id)
            .store_protected(
                &PrivateKeyTarget::PrivateKeyOnMainIdentity,
                1,
                &crate::test_support::keys::secret_bytes(),
                &SecretString::new("identity-password-xx"),
            )
            .expect("seal existing key");

        let err = encode_identity_blob_vault_first(&store, &id, &qi, [])
            .expect_err("must refuse to keyless-store a new key on a protected identity");
        assert!(
            matches!(err, TaskError::IdentityKeyProtectionDowngrade),
            "expected IdentityKeyProtectionDowngrade, got {err:?}"
        );
        // The new key was NOT written keyless (or at all).
        assert_eq!(
            IdentityKeyView::new(&store, id)
                .scheme(&PrivateKeyTarget::PrivateKeyOnMainIdentity, added_id)
                .unwrap(),
            SecretScheme::Absent,
            "no keyless key landed for the newly-added id",
        );
    }

    /// The startup migration likewise skips a protected identity's
    /// resident plaintext rather than writing it keyless — fail closed, persist
    /// nothing, leave it resident for the session.
    #[test]
    fn migrate_skips_keyless_on_protected_identity() {
        use platform_wallet_storage::secrets::SecretString;

        let dir = tempfile::tempdir().unwrap();
        let store = fresh_vault(dir.path());
        let id = id(0x72);
        let (mut qi, added_id) = qi_invault_plus_new_clear();
        IdentityKeyView::new(&store, id)
            .store_protected(
                &PrivateKeyTarget::PrivateKeyOnMainIdentity,
                1,
                &crate::test_support::keys::secret_bytes(),
                &SecretString::new("identity-password-xx"),
            )
            .expect("seal existing key");

        let mut persisted = false;
        let outcome = migrate_keystore_to_vault(&store, &id, &mut qi, [], |_| {
            persisted = true;
            Ok(())
        });
        assert_eq!(outcome.unwrap(), KeystoreMigration::ProtectedSkipped);
        assert!(!persisted, "a protected-skip must persist nothing");
        // No keyless key written for the resident plaintext key.
        assert_eq!(
            IdentityKeyView::new(&store, id)
                .scheme(&PrivateKeyTarget::PrivateKeyOnMainIdentity, added_id)
                .unwrap(),
            crate::wallet_backend::secret_seam::SecretScheme::Absent,
        );
        // The resident plaintext is preserved (it still signs this session).
        assert!(
            qi.private_keys
                .is_in_vault(&(PrivateKeyTarget::PrivateKeyOnMainIdentity, 1)),
        );
    }

    /// The runtime insert/update encoder
    /// (`encode_identity_blob_vault_first`) moves plaintext keys into the vault
    /// FIRST and returns an `InVault`-only blob, so a freshly inserted or
    /// updated identity never lands `Clear` / `AlwaysClear` key bytes in
    /// `det-app.sqlite`. Regression for the gap where the migration only ran on
    /// bulk load while the write paths still serialized plaintext.
    #[test]
    fn write_path_encodes_invault_only_and_vaults_plaintext() {
        use crate::wallet_backend::leak_test_support::assert_no_leak_bytes;

        let dir = tempfile::tempdir().unwrap();
        let store = fresh_vault(dir.path());
        let id = id(0x55);
        let high = crate::test_support::keys::secret_bytes();
        let medium = crate::test_support::keys::secret_bytes();
        let qi = qi_with_plaintext_and_derived(high, medium);

        let blob = encode_identity_blob_vault_first(&store, &id, &qi, []).expect("encode");

        // The persisted blob carries neither plaintext key in any rendered form.
        let rendered = format!("{blob:?}");
        assert_no_leak_bytes(&rendered, &high, "identity write-path blob (HIGH)");
        assert_no_leak_bytes(&rendered, &medium, "identity write-path blob (MEDIUM)");

        // Decoding the stored blob yields no plaintext key variant at all.
        let decoded = QualifiedIdentity::from_bytes(&blob).expect("decode");
        for (_, d) in decoded.private_keys.values() {
            assert!(
                !matches!(d, PrivateKeyData::Clear(_) | PrivateKeyData::AlwaysClear(_)),
                "persisted write-path blob must carry no plaintext key",
            );
        }

        // The plaintext bytes live in the vault, retrievable per (target, key_id).
        let view = IdentityKeyView::new(&store, id);
        assert_eq!(
            *view
                .get(&PrivateKeyTarget::PrivateKeyOnMainIdentity, 1)
                .unwrap()
                .unwrap(),
            high
        );
        assert_eq!(
            *view
                .get(&PrivateKeyTarget::PrivateKeyOnMainIdentity, 2)
                .unwrap()
                .unwrap(),
            medium
        );

        // The caller's in-memory identity keeps its resident keys (signing still
        // works this session) — the encoder operates on a clone.
        let clear_in_caller = qi
            .private_keys
            .values()
            .filter(|(_, d)| matches!(d, PrivateKeyData::Clear(_) | PrivateKeyData::AlwaysClear(_)))
            .count();
        assert_eq!(
            clear_in_caller, 2,
            "the caller's identity must keep its resident plaintext for this session",
        );
    }

    /// Write-fault no-loss ordering. With the vault made unwritable so
    /// `store_all` fails, the migration restores the resident plaintext, does
    /// NOT call persist, and returns the typed storage error — keys are never lost on
    /// a mid-write fault (the write half CRASH-01's read half does not cover).
    #[cfg(unix)]
    #[test]
    fn qa_005_vault_write_fault_leaves_keystore_intact_and_skips_persist() {
        use std::os::unix::fs::PermissionsExt;

        if !crate::test_support::file_modes_deny_access() {
            eprintln!("skipped: file modes do not deny this process access");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let store = fresh_vault(dir.path());
        let id = id(0x22);
        let high = crate::test_support::keys::secret_bytes();
        let medium = crate::test_support::keys::secret_bytes();
        let mut qi = qi_with_plaintext_and_derived(high, medium);
        let before = qi.private_keys.clone();

        // Make the vault's parent dir read-only so the atomic rename-replace
        // `set` fails. (The file backend rewrites the whole file on set.)
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o500))
            .expect("chmod ro");

        let mut persisted = false;
        let outcome = migrate_keystore_to_vault(&store, &id, &mut qi, [], |_| {
            persisted = true;
            Ok(())
        });

        // Restore perms so tempdir cleanup works.
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).ok();

        assert!(outcome.is_err(), "vault failure must propagate");
        assert!(
            !persisted,
            "persist must NOT run when the vault write failed"
        );
        assert_eq!(
            qi.private_keys, before,
            "the resident plaintext keystore must be restored on vault failure"
        );
    }

    /// Scoped key deletion — `clear_identity_vault_keys` removes the deleted identity's vault
    /// keys AND leaves other identities' keys untouched (isolation), via the
    /// public delete entry point. Builds a real `AppContext`-free vault and
    /// drives the free `IdentityKeyView` the deletion uses.
    #[test]
    fn qa_003_identity_key_deletion_is_scoped_and_isolated() {
        let secret_01 = crate::test_support::keys::secret_bytes();
        let secret_02 = crate::test_support::keys::secret_bytes();
        let dir = tempfile::tempdir().unwrap();
        let store = fresh_vault(dir.path());
        let victim = id(0x33);
        let bystander = id(0x44);

        // Both identities have a vaulted key under the same (target, key_id).
        IdentityKeyView::new(&store, victim)
            .store(&PrivateKeyTarget::PrivateKeyOnMainIdentity, 0, &secret_01)
            .unwrap();
        IdentityKeyView::new(&store, bystander)
            .store(&PrivateKeyTarget::PrivateKeyOnMainIdentity, 0, &secret_02)
            .unwrap();

        // Delete the victim's keys the way clear_identity_vault_keys does:
        // enumerate the keystore's (target,key_id) set and delete_all.
        let mut ks = KeyStorage::default();
        let pv = PlatformVersion::latest();
        let pk = IdentityPublicKey::random_key(0, Some(0), pv);
        ks.insert_at(
            (PrivateKeyTarget::PrivateKeyOnMainIdentity, 0),
            (
                QualifiedIdentityPublicKey::from(pk),
                PrivateKeyData::InVault,
            ),
        );
        IdentityKeyView::new(&store, victim)
            .delete_all(ks.keys_set())
            .unwrap();

        assert!(
            IdentityKeyView::new(&store, victim)
                .get(&PrivateKeyTarget::PrivateKeyOnMainIdentity, 0)
                .unwrap()
                .is_none(),
            "victim's vault key must be gone"
        );
        assert_eq!(
            *IdentityKeyView::new(&store, bystander)
                .get(&PrivateKeyTarget::PrivateKeyOnMainIdentity, 0)
                .unwrap()
                .unwrap(),
            secret_02,
            "a different identity's vault key must be untouched (isolation)"
        );
    }

    /// Per-key vault deletion drops the placements it is given and nothing else.
    /// That is what separates it from `clear_identity_vault_keys`, which empties
    /// the identity: dropping one key must leave the identity's remaining keys —
    /// and every other identity's — exactly where they were. Idempotent, because
    /// the remove path calls it without first knowing whether the label is there.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn delete_identity_key_secrets_drops_only_the_named_placement() {
        let secret_01 = crate::test_support::keys::secret_bytes();
        let secret_02 = crate::test_support::keys::secret_bytes();
        const MAIN: PrivateKeyTarget = PrivateKeyTarget::PrivateKeyOnMainIdentity;

        let (ctx, store, _dir) = ctx_with_vault().await;
        let victim = Identifier::from(id(0x61));
        let bystander = Identifier::from(id(0x62));
        for owner in [victim, bystander] {
            let view = IdentityKeyView::new(&store, owner.to_buffer());
            view.store(&MAIN, 0, &secret_01).unwrap();
            view.store(&MAIN, 1, &secret_02).unwrap();
        }

        ctx.delete_identity_key_secrets(&victim, [(MAIN, 0)])
            .expect("delete the named placement");

        let victim_view = IdentityKeyView::new(&store, victim.to_buffer());
        assert!(
            victim_view.get(&MAIN, 0).unwrap().is_none(),
            "the named placement's secret must be gone",
        );
        assert!(
            victim_view.get(&MAIN, 1).unwrap().is_some(),
            "the identity's other key must survive a single-key removal",
        );
        assert!(
            IdentityKeyView::new(&store, bystander.to_buffer())
                .get(&MAIN, 0)
                .unwrap()
                .is_some(),
            "another identity's key at the same placement must be untouched",
        );

        ctx.delete_identity_key_secrets(&victim, [(MAIN, 0)])
            .expect("deleting an already-gone placement is not an error");
    }

    /// Removal ordering is a safety property, not a style choice: the vault-key
    /// delete is the one irreversible step (Platform can re-supply the identity,
    /// nothing can re-supply the keys), so it must be unreachable until the
    /// identity is already gone from local storage. Failing a step in the middle
    /// of the delete must therefore leave every key where it was, rather than
    /// leaving a "zombie" — an identity still on file whose keys are gone.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_failed_identity_delete_never_destroys_the_vault_keys() {
        const MAIN: PrivateKeyTarget = PrivateKeyTarget::PrivateKeyOnMainIdentity;
        let high = crate::test_support::keys::secret_bytes();
        let medium = crate::test_support::keys::secret_bytes();

        let staged = stage_identity_with_vaulted_keys(high, medium).await;
        let kv = staged.ctx.det_kv().expect("identity kv");

        // Break the Global enumeration index so the delete fails partway: the
        // index read no longer decodes, which is the same shape as a store that
        // goes away mid-operation.
        kv.put(
            DetScope::Global,
            IDENTITY_INDEX_KEY,
            &"not an identity index".to_string(),
        )
        .expect("corrupt the enumeration index");

        let error = staged
            .ctx
            .delete_local_qualified_identity(&staged.id)
            .expect_err("an unreadable index must fail the delete");
        assert!(
            !matches!(error, TaskError::WalletStorageNotReady),
            "the delete must reach the index step, not stop at the migration guard: {error:?}"
        );

        let view = IdentityKeyView::new(&staged.store, staged.id.to_buffer());
        assert_eq!(
            *view
                .get(&MAIN, 1)
                .unwrap()
                .expect("the HIGH key must survive a failed delete"),
            high,
        );
        assert_eq!(
            *view
                .get(&MAIN, 2)
                .unwrap()
                .expect("the MEDIUM key must survive a failed delete"),
            medium,
        );
        assert!(
            staged
                .ctx
                .stored_identity_blob(&staged.id)
                .expect("read the blob")
                .is_some(),
            "the identity record must survive a failed delete, so a retry still has something to delete"
        );
    }

    /// `is_identity_listed` is the primitive `remove_identity` uses to tell a
    /// benign "removed, cleanup still pending" failure apart from a real
    /// "never removed" one: it must track the Global index, not the blob —
    /// `purge_identity_scope`'s first step drops the blob before the index
    /// removal that actually delists the identity has even run for the case
    /// this distinction exists to catch (a failure strictly after delisting).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn identity_removal_cancels_executable_journal_targets_and_preserves_uncertainty() {
        let secret_77 = crate::test_support::keys::secret_bytes();
        let secret_88 = crate::test_support::keys::secret_bytes();
        let staged = stage_identity_with_vaulted_keys(secret_77, secret_88).await;
        let imported = staged
            .ctx
            .get_local_qualified_identity(&staged.id)
            .unwrap()
            .unwrap();
        let mut operations = Vec::new();
        for (index, status) in [
            DpnsVoteTargetStatus::Scheduled,
            DpnsVoteTargetStatus::Queued,
            DpnsVoteTargetStatus::Submitting,
            DpnsVoteTargetStatus::Confirming,
            DpnsVoteTargetStatus::Unconfirmed,
        ]
        .into_iter()
        .enumerate()
        {
            let mut operation = scheduled_operation(staged.id, index as u8 + 1, "removed", status);
            if index == 0 {
                let mut sibling = operation.targets[0].clone();
                sibling.target.key.voter_id = Identifier::from([99; 32]);
                operation.targets.push(sibling);
            }
            staged
                .ctx
                .insert_dpns_vote_operation(&mut operation, None)
                .unwrap();
            operations.push(operation);
        }
        staged
            .ctx
            .delete_local_qualified_identity(&staged.id)
            .unwrap();
        for (index, operation) in operations.iter().enumerate() {
            let saved = staged
                .ctx
                .dpns_vote_operation(operation.id)
                .unwrap()
                .unwrap();
            let expected = if index < 3 {
                DpnsVoteTargetStatus::Cancelled
            } else {
                operation.targets[0].status
            };
            assert_eq!(saved.targets[0].status, expected);
            if index == 0 {
                assert_eq!(saved.targets[1].status, DpnsVoteTargetStatus::Scheduled);
            }
        }
        let cancelled = &operations[2];
        let key = &cancelled.targets[0].target.key;
        assert!(
            !staged
                .ctx
                .mark_dpns_vote_broadcast(cancelled.id, key)
                .unwrap()
        );
        staged
            .ctx
            .update_dpns_vote_target(cancelled.id, key, DpnsVoteTargetStatus::Scheduled, None)
            .unwrap();
        assert_eq!(
            staged
                .ctx
                .dpns_vote_operation(cancelled.id)
                .unwrap()
                .unwrap()
                .targets[0]
                .status,
            DpnsVoteTargetStatus::Cancelled
        );
        staged
            .ctx
            .insert_local_qualified_identity(&imported, &None)
            .unwrap();
        staged
            .ctx
            .recover_interrupted_dpns_vote_operations()
            .unwrap();
        assert!(
            !staged
                .ctx
                .queue_scheduled_dpns_vote_target(cancelled.id, key)
                .unwrap()
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn identity_removal_cleanup_cancels_votes_left_by_an_interrupted_removal() {
        let secret_77 = crate::test_support::keys::secret_bytes();
        let secret_88 = crate::test_support::keys::secret_bytes();
        let staged = stage_identity_with_vaulted_keys(secret_77, secret_88).await;
        let kv = staged.ctx.det_kv().unwrap();
        let id = staged.id.to_buffer();
        // The vote is scheduled while the identity is still loaded, so the
        // interrupted removal below leaves it for the cleanup to cancel.
        let mut scheduled =
            scheduled_operation(staged.id, 9, "interrupted", DpnsVoteTargetStatus::Scheduled);
        staged
            .ctx
            .insert_dpns_vote_operation(&mut scheduled, None)
            .unwrap();
        let placements = staged.ctx.pending_vault_key_placements(&kv, &id).unwrap();
        staged
            .ctx
            .persist_vault_cleanup_manifest(&kv, &id, &placements)
            .unwrap();
        staged.ctx.mark_identity_unloaded(&kv, &id).unwrap();
        index_remove_identity(&kv, &id).unwrap();

        staged.ctx.resume_pending_vault_cleanups();

        assert_eq!(
            staged
                .ctx
                .dpns_vote_operation(scheduled.id)
                .unwrap()
                .unwrap()
                .targets[0]
                .status,
            DpnsVoteTargetStatus::Cancelled
        );
        assert!(
            !staged
                .ctx
                .queue_scheduled_dpns_vote_target(scheduled.id, &scheduled.targets[0].target.key)
                .unwrap()
        );
    }

    /// An edit targets a loaded identity: one off the roster with its blob
    /// kept is refused, not put back on the roster.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_edit_refuses_an_identity_off_the_roster() {
        let staged = stage_identity_with_vaulted_keys(
            crate::test_support::keys::secret_bytes(),
            crate::test_support::keys::secret_bytes(),
        )
        .await;
        unlist_identity(&staged.ctx, &staged.id);

        let plain = staged
            .ctx
            .edit_local_qualified_identity(&staged.id, |_| Ok(()));
        let observed = staged.ctx.edit_local_qualified_identity_observed(
            &staged.id,
            crate::model::identity_balance::BalanceProvenance::ObservedAt(7),
            |_| Ok(()),
        );

        assert!(matches!(plain, Err(TaskError::IdentityNotFoundLocally)));
        assert!(matches!(observed, Err(TaskError::IdentityNotFoundLocally)));
        assert!(!staged.ctx.is_identity_listed(&staged.id).unwrap());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn is_identity_listed_tracks_the_index_not_the_blob() {
        let secret_77 = crate::test_support::keys::secret_bytes();
        let secret_88 = crate::test_support::keys::secret_bytes();
        let staged = stage_identity_with_vaulted_keys(secret_77, secret_88).await;
        let kv = staged.ctx.det_kv().expect("identity kv");

        assert!(
            staged
                .ctx
                .is_identity_listed(&staged.id)
                .expect("read listed state"),
            "a freshly staged identity must be listed"
        );

        // Drop the blob directly, leaving the index untouched — the inverse
        // of the failure window this helper exists to distinguish.
        kv.delete(DetScope::Identity(&staged.id.to_buffer()), IDENTITY_KEY)
            .expect("drop the blob");
        assert!(
            staged
                .ctx
                .is_identity_listed(&staged.id)
                .expect("read listed state"),
            "the index, not the blob, is authoritative: a blob-only removal \
             must still read as listed"
        );

        index_remove_identity(&kv, &staged.id.to_buffer()).expect("remove from the index");
        assert!(
            !staged
                .ctx
                .is_identity_listed(&staged.id)
                .expect("read listed state"),
            "once the index entry is gone, the identity must read as unlisted"
        );
    }

    /// The other half of the ordering contract. Deferring the vault delete must
    /// not quietly turn it into a no-op: the delete set is read from the blob,
    /// so reading it after `purge_identity_scope` drops that blob would strand
    /// every private key in the vault. A completed removal leaves nothing.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_successful_identity_delete_leaves_no_orphaned_vault_key() {
        let secret_cc = crate::test_support::keys::secret_bytes();
        let secret_dd = crate::test_support::keys::secret_bytes();
        const MAIN: PrivateKeyTarget = PrivateKeyTarget::PrivateKeyOnMainIdentity;

        let staged = stage_identity_with_vaulted_keys(secret_cc, secret_dd).await;

        staged
            .ctx
            .delete_local_qualified_identity(&staged.id)
            .expect("delete the staged identity");

        let view = IdentityKeyView::new(&staged.store, staged.id.to_buffer());
        for key_id in [1, 2] {
            assert!(
                view.get(&MAIN, key_id).unwrap().is_none(),
                "key {key_id} must not be stranded in the vault after a completed delete"
            );
        }
        assert!(
            staged
                .ctx
                .stored_identity_blob(&staged.id)
                .expect("read the blob")
                .is_none(),
            "the identity record must be gone after a completed delete"
        );
        assert!(
            !load_identity_index(&staged.ctx.det_kv().expect("identity kv"))
                .expect("read the index")
                .contains(&staged.id.to_buffer()),
            "the identity must be unlisted after a completed delete"
        );
    }

    /// `purge_identity_scope` is not atomic: it can fail on its own last step
    /// (deleting top-up history) after its first step has
    /// already deleted `IDENTITY_KEY` — the blob `identity_vault_key_placements`
    /// needs to re-derive a delete set. Without a durable manifest, a retry
    /// after such a failure would read an empty placement set from the (now
    /// gone) blob and report success while every vault key stays orphaned.
    /// The manifest persisted before the first mutation must survive that
    /// failure and let a retry still find and delete every key.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_retry_after_purge_partially_fails_still_recovers_every_key() {
        const MAIN: PrivateKeyTarget = PrivateKeyTarget::PrivateKeyOnMainIdentity;
        let high = crate::test_support::keys::secret_bytes();
        let low = crate::test_support::keys::secret_bytes();

        let staged = stage_identity_with_vaulted_keys(high, low).await;
        let kv = staged.ctx.det_kv().expect("identity kv");

        fail_removals_after_delisting(&staged.ctx);

        let error = staged
            .ctx
            .delete_local_qualified_identity(&staged.id)
            .expect_err("a top-up delete failure must fail the delete");
        assert!(
            !matches!(error, TaskError::WalletStorageNotReady),
            "the delete must reach purge_identity_scope, not stop at the migration guard: {error:?}"
        );
        assert!(
            staged
                .ctx
                .stored_identity_blob(&staged.id)
                .expect("read the blob")
                .is_none(),
            "purge_identity_scope's first delete must already have removed the blob \
             before its own later step failed"
        );

        staged
            .ctx
            .delete_local_qualified_identity(&staged.id)
            .expect("the retry must complete after the one-shot failure");

        let view = IdentityKeyView::new(&staged.store, staged.id.to_buffer());
        for key_id in [1, 2] {
            assert!(
                view.get(&MAIN, key_id).unwrap().is_none(),
                "key {key_id} must not be stranded: the manifest from the failed \
                 attempt must have survived to inform the retry"
            );
        }
        assert!(
            kv.get::<Vec<(StoredPrivateKeyTarget, KeyID)>>(
                DetScope::Global,
                &vault_cleanup_pending_key(&staged.id.to_buffer())
            )
            .expect("read the manifest slot")
            .is_none(),
            "the manifest must be cleared once every key is confirmed deleted"
        );
    }

    /// The reachable form of the retry above: once `index_remove_identity`
    /// has run, the identity is gone from the Global index and therefore off
    /// every roster-backed screen — nothing in the UI can call
    /// `delete_local_qualified_identity` again for it. The manifest must be
    /// recoverable without that call: the boot-time sweep is the only
    /// reachable path back to keys orphaned this way.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn resume_pending_vault_cleanups_recovers_a_manifest_no_ui_can_reach() {
        const MAIN: PrivateKeyTarget = PrivateKeyTarget::PrivateKeyOnMainIdentity;
        let high = crate::test_support::keys::secret_bytes();
        let low = crate::test_support::keys::secret_bytes();

        let staged = stage_identity_with_vaulted_keys(high, low).await;
        let kv = staged.ctx.det_kv().expect("identity kv");
        let id_buf = staged.id.to_buffer();

        // Simulate a crash between the manifest write and `purge_identity_scope`
        // ever starting — the manifest is durable and the identity is already
        // off the roster, but its blob, top-up history, and a scheduled vote
        // are all still sitting untouched in Identity scope. Built directly
        // (not via a failing `delete_local_qualified_identity` call) because
        // `purge_identity_scope`'s first two steps are unconditional deletes
        // that cannot be made to fail independently of its last step — going
        // through the real call would always leave the blob and top-ups
        // already gone, proving nothing about whether the sweep re-purges.
        let vault_keys = staged
            .ctx
            .identity_vault_key_placements(&kv, &id_buf)
            .expect("read the live placements before removing from the index");
        staged
            .ctx
            .persist_vault_cleanup_manifest(&kv, &id_buf, &vault_keys)
            .expect("persist the manifest");
        index_remove_identity(&kv, &id_buf).expect("remove from the roster");
        kv.put(
            DetScope::Identity(&id_buf),
            TOP_UPS_KEY,
            &std::collections::BTreeMap::from([(0u32, 5u64)]),
        )
        .expect("stage a top-up entry purge_identity_scope never reached");
        staged.ctx.resume_pending_vault_cleanups();

        let view = IdentityKeyView::new(&staged.store, id_buf);
        for key_id in [1, 2] {
            assert!(
                view.get(&MAIN, key_id).unwrap().is_none(),
                "key {key_id} must be recovered by the sweep even with no UI path left to reach it"
            );
        }
        assert!(
            staged
                .ctx
                .stored_identity_blob(&staged.id)
                .expect("read the blob")
                .is_none(),
            "the sweep's purge_identity_scope re-run must leave the blob gone"
        );
        assert!(
            kv.get::<std::collections::BTreeMap<u32, u64>>(
                DetScope::Identity(&id_buf),
                TOP_UPS_KEY
            )
            .expect("read top-ups")
            .is_none(),
            "the sweep must drain the top-up history left behind by the interrupted purge"
        );
        assert!(
            kv.get::<Vec<(StoredPrivateKeyTarget, KeyID)>>(
                DetScope::Global,
                &vault_cleanup_pending_key(&id_buf)
            )
            .expect("read the manifest slot")
            .is_none(),
            "the manifest must be cleared once the sweep confirms every key deleted"
        );
    }

    /// REGRESSION — a boot that goes through `prepare_storage` must still run
    /// the pending vault-cleanup sweep.
    ///
    /// The sweep normally rides `bootstrap_loaded_wallets` inside
    /// `ensure_wallet_backend`, which the storage gate now calls while holding
    /// `prepare_gate` and while `MigrationStep::Wiring` is published. Both of the
    /// sweep's guards therefore trip — its `try_lock` loses to the gate, and its
    /// in-progress check sees the published step — and it skips at DEBUG level
    /// saying it will retry next boot. The next boot takes the same gate at the
    /// same point and skips identically, forever, so vault keys orphaned by an
    /// interrupted removal accumulate with no recovery path and no user-visible
    /// signal.
    ///
    /// Asserting through `prepare_storage` rather than calling the sweep
    /// directly is the entire point: a test that calls the sweep itself passes
    /// happily while boot never reaches it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn prepare_storage_still_runs_the_pending_vault_cleanup_sweep() {
        const MAIN: PrivateKeyTarget = PrivateKeyTarget::PrivateKeyOnMainIdentity;
        let high = crate::test_support::keys::secret_bytes();
        let low = crate::test_support::keys::secret_bytes();

        let staged = stage_identity_with_vaulted_keys(high, low).await;
        let kv = staged.ctx.det_kv().expect("identity kv");
        let id_buf = staged.id.to_buffer();

        // An identity already off the roster with a durable manifest: exactly the
        // state only the boot sweep can still recover.
        let vault_keys = staged
            .ctx
            .identity_vault_key_placements(&kv, &id_buf)
            .expect("read the live placements before removing from the index");
        staged
            .ctx
            .persist_vault_cleanup_manifest(&kv, &id_buf, &vault_keys)
            .expect("persist the manifest");
        index_remove_identity(&kv, &id_buf).expect("remove from the roster");

        let (tx, _rx) = tokio::sync::mpsc::channel::<crate::backend_task::TaskResult>(32);
        let sender = crate::utils::egui_mpsc::SenderAsync::new(tx, egui::Context::default());
        staged
            .ctx
            .prepare_storage(sender)
            .await
            .expect("storage preparation should succeed offline");

        let view = IdentityKeyView::new(&staged.store, id_buf);
        for key_id in [1, 2] {
            assert!(
                view.get(&MAIN, key_id).unwrap().is_none(),
                "key {key_id} is still in the vault: the gate skipped the sweep, and \
                 every later boot will skip it the same way",
            );
        }
        assert!(
            kv.get::<Vec<(StoredPrivateKeyTarget, KeyID)>>(
                DetScope::Global,
                &vault_cleanup_pending_key(&id_buf)
            )
            .expect("read the manifest slot")
            .is_none(),
            "the manifest must be cleared by the sweep the gate drives",
        );
    }

    /// The same guarantee on the drain's FAILURE path.
    ///
    /// Keys orphaned by an earlier interrupted removal do not become less
    /// orphaned because this launch's storage update failed — and a drain that
    /// fails deterministically (a version-window mismatch is exactly that) would
    /// otherwise postpone the sweep on every future launch too. The manifests it
    /// consumes are written by identity removal, never by a migration, so they
    /// always predate the run that failed.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn prepare_storage_runs_the_sweep_even_when_the_drain_fails() {
        const MAIN: PrivateKeyTarget = PrivateKeyTarget::PrivateKeyOnMainIdentity;
        let high = crate::test_support::keys::secret_bytes();
        let low = crate::test_support::keys::secret_bytes();

        let staged = stage_identity_with_vaulted_keys(high, low).await;
        let kv = staged.ctx.det_kv().expect("identity kv");
        let id_buf = staged.id.to_buffer();

        let vault_keys = staged
            .ctx
            .identity_vault_key_placements(&kv, &id_buf)
            .expect("read the live placements before removing from the index");
        staged
            .ctx
            .persist_vault_cleanup_manifest(&kv, &id_buf, &vault_keys)
            .expect("persist the manifest");
        index_remove_identity(&kv, &id_buf).expect("remove from the roster");

        // Force the drain to fail before it does any work: a stored version
        // below the direct-upgrade window is rejected by
        // `validate_saved_data_for_migration`, deterministically, every launch.
        staged
            .ctx
            .db
            .execute(
                "INSERT INTO settings (id, database_version) VALUES (1, 1)
                 ON CONFLICT(id) DO UPDATE SET database_version = 1",
                [],
            )
            .expect("write a too-old legacy database version");

        let (tx, _rx) = tokio::sync::mpsc::channel::<crate::backend_task::TaskResult>(32);
        let sender = crate::utils::egui_mpsc::SenderAsync::new(tx, egui::Context::default());
        let outcome = staged.ctx.prepare_storage(sender).await;
        assert!(
            outcome.is_err(),
            "the fixture must actually fail the drain, or this proves nothing",
        );

        let view = IdentityKeyView::new(&staged.store, id_buf);
        for key_id in [1, 2] {
            assert!(
                view.get(&MAIN, key_id).unwrap().is_none(),
                "key {key_id} is still in the vault: a failed drain must not also \
                 strand the keys an earlier removal orphaned",
            );
        }
        assert!(
            kv.get::<Vec<(StoredPrivateKeyTarget, KeyID)>>(
                DetScope::Global,
                &vault_cleanup_pending_key(&id_buf)
            )
            .expect("read the manifest slot")
            .is_none(),
            "the manifest must be cleared even though the drain failed",
        );
    }

    /// The sweep's mirror-image hazard. `index_remove_identity` runs *after*
    /// the manifest is persisted, so a failure in that write leaves a manifest
    /// behind for an identity that is still on the roster, still holding a live
    /// blob, and still fully usable. Resuming such a manifest would delete the
    /// keys of an identity the user can still see and was told was *not*
    /// removed — the exact zombie
    /// `a_failed_identity_delete_never_destroys_the_vault_keys` exists to
    /// forbid, arriving one boot later. The sweep must therefore resume only
    /// what the roster confirms is already gone.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn resume_pending_vault_cleanups_spares_an_identity_still_on_the_roster() {
        const MAIN: PrivateKeyTarget = PrivateKeyTarget::PrivateKeyOnMainIdentity;
        let high = crate::test_support::keys::secret_bytes();
        let low = crate::test_support::keys::secret_bytes();

        let staged = stage_identity_with_vaulted_keys(high, low).await;
        let kv = staged.ctx.det_kv().expect("identity kv");
        let id_buf = staged.id.to_buffer();

        // Fail the delete *at* `index_remove_identity`, after the manifest is
        // already durable: an unreadable index makes its own load step error.
        kv.put(
            DetScope::Global,
            IDENTITY_INDEX_KEY,
            &"not an identity index".to_string(),
        )
        .expect("corrupt the identity index");

        staged
            .ctx
            .delete_local_qualified_identity(&staged.id)
            .expect_err("index_remove_identity must fail on an unreadable index");
        assert!(
            kv.get::<Vec<(StoredPrivateKeyTarget, KeyID)>>(
                DetScope::Global,
                &vault_cleanup_pending_key(&id_buf)
            )
            .expect("read the manifest slot")
            .is_some(),
            "precondition: the failed delete must have left a manifest behind"
        );

        // The index write never landed, so on the next boot the identity is
        // still listed exactly as it was — the removal never happened.
        kv.put(DetScope::Global, IDENTITY_INDEX_KEY, &vec![id_buf])
            .expect("restore the untouched index");

        staged.ctx.resume_pending_vault_cleanups();

        let view = IdentityKeyView::new(&staged.store, id_buf);
        for key_id in [1, 2] {
            assert!(
                view.get(&MAIN, key_id).unwrap().is_some(),
                "key {key_id} belongs to an identity still on the roster; the sweep \
                 must not delete it"
            );
        }
        assert!(
            load_identity_index(&kv)
                .expect("read the index")
                .contains(&id_buf),
            "the identity must still be listed, making the UI retry path reachable"
        );
        assert!(
            kv.get::<Vec<(StoredPrivateKeyTarget, KeyID)>>(
                DetScope::Global,
                &vault_cleanup_pending_key(&id_buf)
            )
            .expect("read the manifest slot")
            .is_some(),
            "the manifest must be retained: its keys are not confirmed absent, so \
             clearing it here would discard the delete set a retry still needs"
        );
    }

    /// The sweep's "still listed?" check and a concurrent re-import's write
    /// both touch this identity's roster entry and vault keys; without a
    /// shared lock the two could interleave so the sweep deletes keys a
    /// re-import just wrote for a live identity. `identity_record_lock` — the
    /// same lock [`AppContext::insert_local_qualified_identity`] takes before
    /// touching this identity's k/v — must serialize the two: whichever one
    /// the sweep observes after acquiring it is the ground truth, so a
    /// re-import that lands first must be honored, never overwritten.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn resume_pending_vault_cleanups_is_serialized_against_a_concurrent_reimport() {
        const MAIN: PrivateKeyTarget = PrivateKeyTarget::PrivateKeyOnMainIdentity;
        let high = crate::test_support::keys::secret_bytes();
        let low = crate::test_support::keys::secret_bytes();

        let staged = stage_identity_with_vaulted_keys(high, low).await;
        let kv = staged.ctx.det_kv().expect("identity kv");
        let id_buf = staged.id.to_buffer();

        // Leave a manifest behind for an unlisted identity — the sweep's
        // normal entry condition — via the same crash simulation as above:
        // the index write landed, but `purge_identity_scope` never got the
        // chance to run.
        let vault_keys = staged
            .ctx
            .identity_vault_key_placements(&kv, &id_buf)
            .expect("read the live placements before removing from the index");
        staged
            .ctx
            .persist_vault_cleanup_manifest(&kv, &id_buf, &vault_keys)
            .expect("persist the manifest");
        index_remove_identity(&kv, &id_buf).expect("remove from the roster");

        // Hold this identity's own record lock ourselves, simulating a
        // concurrent `insert_local_qualified_identity` re-import already in
        // flight when the boot sweep starts.
        let lock = staged.ctx.identity_record_lock(staged.id);
        let guard = lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        // Only the sweep thread reports to this probe, so its count rises for
        // the sweep and for nothing else — no baseline to subtract, and no
        // other test's record-lock traffic can stand in for the sweep's.
        let probe = LockProbe::new();
        let sweep_probe = probe.clone();

        let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
        let sweep_ctx = Arc::clone(&staged.ctx);
        let sweep = std::thread::spawn(move || {
            let _attached = sweep_probe.attach();
            sweep_ctx.resume_pending_vault_cleanups();
            let _ = done_tx.send(());
        });

        // Wait — without a deadline — for the sweep to reach the point just
        // before it blocks on this identity's record lock. A timeout here
        // would prove nothing: a sweep that has not started yet and a sweep
        // parked on the lock are indistinguishable by elapsed time, so a slow
        // worker would let the assertion below pass against a sweep that never
        // took the lock at all.
        while probe.count(LockSite::RecordRequest) == 0 {
            std::thread::yield_now();
        }

        // It has asked for the lock and we hold it, so it can only be blocked
        // acquiring it. Anything else — in particular finishing, having
        // deleted the keys — is the bug.
        assert!(
            matches!(
                done_rx.try_recv(),
                Err(std::sync::mpsc::TryRecvError::Empty)
            ),
            "the sweep must block on this identity's record lock while a \
             re-import holds it, not race ahead and delete its keys"
        );

        // The re-import completes: re-list the identity, then release the
        // lock — mirroring `insert_local_qualified_identity`'s own order of
        // operations under the same guard.
        index_add_identity(&kv, &id_buf).expect("re-list the identity");
        drop(guard);

        done_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("the sweep must proceed and finish once the lock is released");
        sweep.join().expect("sweep thread must not panic");

        let view = IdentityKeyView::new(&staged.store, id_buf);
        for key_id in [1, 2] {
            assert!(
                view.get(&MAIN, key_id).unwrap().is_some(),
                "key {key_id} belongs to an identity the lock-holder re-listed \
                 before releasing; the sweep must see that fresh state — read \
                 after it acquires the lock, not before — and skip deleting it"
            );
        }
        assert!(
            load_identity_index(&kv)
                .expect("read the index")
                .contains(&id_buf),
            "the re-import must have won: the identity is listed again"
        );
    }

    /// A removal is reported by what happened to the keys, not by what happened
    /// to the bookkeeping. Once the vault delete lands the keys are gone, and a
    /// manifest clear that fails afterwards leaves only a stale Global record
    /// the next boot's sweep drops on its own. Propagating that failure would
    /// tell the user their private keys are still on this device — the opposite
    /// of the truth — and would raise a cleanup-pending warning for an identity
    /// with nothing left to clean up. The other half of the distinction, a
    /// cleanup that really is outstanding because the keys are still there, is
    /// asserted by `remove_identity`'s deferred-cleanup tests.
    #[test]
    fn a_manifest_clear_failure_after_the_keys_are_deleted_still_completes_the_removal() {
        let secret_11 = crate::test_support::keys::secret_bytes();
        const MAIN: PrivateKeyTarget = PrivateKeyTarget::PrivateKeyOnMainIdentity;

        let dir = tempfile::tempdir().unwrap();
        let store = fresh_vault(dir.path());
        let failing = Arc::new(FailingKv::default());
        let kv = DetKv::from_store(failing.clone());
        let id_buf = id(1);
        let manifest_key = vault_cleanup_pending_key(&id_buf);

        let view = IdentityKeyView::new(&store, id_buf);
        view.store(&MAIN, 1, &secret_11).expect("vault the key");
        kv.put(
            DetScope::Global,
            &manifest_key,
            &vec![(StoredPrivateKeyTarget::from(MAIN), 1 as KeyID)],
        )
        .expect("stage the manifest the delete is meant to clear");

        failing.fail_all_deletes(true);
        view.delete_all([(MAIN, 1)]).expect("delete keys");
        clear_vault_cleanup_manifest(&kv, &id_buf);

        assert!(
            view.get(&MAIN, 1).unwrap().is_none(),
            "the vault delete must have landed before the manifest clear was even attempted"
        );
        failing.fail_all_deletes(false);
        assert!(
            kv.get::<Vec<(StoredPrivateKeyTarget, KeyID)>>(DetScope::Global, &manifest_key)
                .expect("read the manifest slot")
                .is_some(),
            "the manifest must survive its failed clear, so the next boot's sweep still \
             finds it and re-runs the idempotent deletes"
        );
    }

    // ---------------------------------------------------------------
    // Unloading is a per-device decision: automatic discovery must not
    // undo it, and only a deliberate load may.
    // ---------------------------------------------------------------

    /// The user is told removal destroys the keys and a backup is the only way
    /// back in. Nothing else on disk distinguishes a removed identity from one
    /// that was never here, so without this marker the next discovery pass
    /// re-derives it and puts it straight back.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn removing_an_identity_records_that_it_was_unloaded() {
        let secret_aa = crate::test_support::keys::secret_bytes();
        let secret_bb = crate::test_support::keys::secret_bytes();
        let staged = stage_identity_with_vaulted_keys(secret_aa, secret_bb).await;
        let kv = staged.ctx.det_kv().expect("identity kv");
        let id = staged.id.to_buffer();

        assert!(
            !staged
                .ctx
                .is_identity_unloaded(&kv, &id)
                .expect("read the marker"),
            "a stored identity must not carry an unload marker",
        );

        staged
            .ctx
            .delete_local_qualified_identity(&staged.id)
            .expect("remove the identity");

        assert!(
            staged
                .ctx
                .is_identity_unloaded(&kv, &id)
                .expect("read the marker"),
            "removal must record the unload, or discovery has nothing to consult",
        );
    }

    /// The removal is only durable if the automatic passes honour it: the boot
    /// sweep, the post-unlock pass and a wallet import all re-derive the same
    /// identity from the still-loaded wallet.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn automatic_discovery_does_not_restore_an_unloaded_identity() {
        let secret_aa = crate::test_support::keys::secret_bytes();
        let secret_bb = crate::test_support::keys::secret_bytes();
        let staged = stage_identity_with_vaulted_keys(secret_aa, secret_bb).await;
        let mut rediscovered = staged
            .ctx
            .get_local_qualified_identity(&staged.id)
            .expect("read the staged identity")
            .expect("identity present");

        staged
            .ctx
            .delete_local_qualified_identity(&staged.id)
            .expect("remove the identity");

        let stored = staged
            .ctx
            .store_discovered_identity(
                &mut rediscovered,
                &None,
                DiscoveryIntent::Automatic,
                crate::model::identity_balance::BalanceProvenance::Unobserved,
            )
            .expect("a refusal is not an error");

        assert!(
            !stored,
            "discovery must refuse an identity the user unloaded"
        );
        assert!(
            staged
                .ctx
                .get_local_qualified_identity(&staged.id)
                .expect("read back")
                .is_none(),
            "the refused identity must stay off disk",
        );
        assert!(
            !staged
                .ctx
                .local_identity_ids()
                .expect("read the roster")
                .contains(&staged.id),
            "the refused identity must stay off the roster, or it reappears on every screen",
        );
    }

    /// A discovery pass that read the record *before* the removal takes the
    /// refresh branch, not the insert branch, and its write lands after the
    /// removal finished. Sequential here because that ordering is the whole
    /// content of the race: read before, write after.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_discovery_that_read_the_record_first_cannot_write_it_back() {
        let secret_aa = crate::test_support::keys::secret_bytes();
        let secret_bb = crate::test_support::keys::secret_bytes();
        let staged = stage_identity_with_vaulted_keys(secret_aa, secret_bb).await;
        // The in-flight pass's own snapshot, taken while the identity is still
        // stored — which is what sends it down the refresh branch.
        let mut in_flight = staged
            .ctx
            .get_local_qualified_identity(&staged.id)
            .expect("read the staged identity")
            .expect("identity present");

        staged
            .ctx
            .delete_local_qualified_identity(&staged.id)
            .expect("remove the identity");

        let stored = staged
            .ctx
            .store_discovered_identity(
                &mut in_flight,
                &None,
                DiscoveryIntent::Automatic,
                crate::model::identity_balance::BalanceProvenance::Unobserved,
            )
            .expect("a refusal is not an error");

        assert!(
            !stored,
            "a snapshot taken before the removal must not outlive it",
        );
        assert!(
            staged
                .ctx
                .stored_identity_blob(&staged.id)
                .expect("read the blob")
                .is_none(),
            "the removed identity's blob must stay gone",
        );
    }

    /// Proves the marker check is *inside* the record lock rather than before
    /// it: the discovery thread is parked on the lock — observably, by count,
    /// not by elapsed time — while the removal it must honour is recorded.
    /// Move the check above the acquisition and the parked thread has already
    /// decided "not unloaded" before this test writes the marker.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_discovery_parked_on_the_record_lock_still_sees_the_removal() {
        let secret_aa = crate::test_support::keys::secret_bytes();
        let secret_bb = crate::test_support::keys::secret_bytes();
        let staged = stage_identity_with_vaulted_keys(secret_aa, secret_bb).await;
        let mut in_flight = staged
            .ctx
            .get_local_qualified_identity(&staged.id)
            .expect("read the staged identity")
            .expect("identity present");

        let lock = staged.ctx.identity_record_lock(staged.id);
        let guard = lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        let probe = LockProbe::new();
        let discovery_probe = probe.clone();
        let ctx = Arc::clone(&staged.ctx);
        let discovery = std::thread::spawn(move || {
            let _attached = discovery_probe.attach();
            ctx.store_discovered_identity(
                &mut in_flight,
                &None,
                DiscoveryIntent::Automatic,
                crate::model::identity_balance::BalanceProvenance::Unobserved,
            )
        });

        // Unbounded on purpose: the discovery thread cannot acquire a lock this
        // test holds, so the count it is waited on only ever settles one way.
        // A bound here would be a deadline, and a deadline would let the thread
        // be counted as parked when it had merely not started. The count is
        // this test's own probe, so no other test's record-lock traffic can
        // end the wait either.
        while probe.count(LockSite::DiscoveryRecordWait) == 0 {
            std::thread::yield_now();
        }

        let kv = staged.ctx.det_kv().expect("identity kv");
        let id = staged.id.to_buffer();
        staged
            .ctx
            .mark_identity_unloaded(&kv, &id)
            .expect("record the unload");
        kv.delete(DetScope::Identity(&id), IDENTITY_KEY)
            .expect("drop the record");
        index_remove_identity(&kv, &id).expect("delist the identity");
        drop(guard);

        let stored = discovery
            .join()
            .expect("the discovery thread must not panic")
            .expect("a refusal is not an error");

        assert!(
            !stored,
            "a discovery blocked across a removal must re-read the marker, not its own \
             earlier answer",
        );
        assert!(
            staged
                .ctx
                .stored_identity_blob(&staged.id)
                .expect("read the blob")
                .is_none(),
            "the removed identity's blob must stay gone",
        );
    }

    /// The one thing that means the user changed their mind: asking for the
    /// identity back. Loading it must both store it and retire the marker, so
    /// later automatic passes keep it refreshed rather than refusing it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn deliberately_loading_an_identity_retires_its_unload_marker() {
        let secret_aa = crate::test_support::keys::secret_bytes();
        let secret_bb = crate::test_support::keys::secret_bytes();
        let staged = stage_identity_with_vaulted_keys(secret_aa, secret_bb).await;
        let mut reloaded = staged
            .ctx
            .get_local_qualified_identity(&staged.id)
            .expect("read the staged identity")
            .expect("identity present");

        staged
            .ctx
            .delete_local_qualified_identity(&staged.id)
            .expect("remove the identity");

        staged
            .ctx
            .insert_local_qualified_identity(&reloaded, &None)
            .expect("load the identity back");

        let kv = staged.ctx.det_kv().expect("identity kv");
        assert!(
            !staged
                .ctx
                .is_identity_unloaded(&kv, &staged.id.to_buffer())
                .expect("read the marker"),
            "a deliberate load must retire the marker",
        );
        assert!(
            staged
                .ctx
                .store_discovered_identity(
                    &mut reloaded,
                    &None,
                    DiscoveryIntent::Automatic,
                    crate::model::identity_balance::BalanceProvenance::Unobserved
                )
                .expect("store"),
            "with the marker retired, discovery must keep the identity refreshed again",
        );
    }

    /// The devnet wipe destroys the same keys the per-identity removal does,
    /// and leaves the same wallets loaded, so it needs the same marker — or the
    /// next discovery pass hands the developer back everything they just
    /// cleared.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_devnet_wipe_records_every_identity_it_clears_as_unloaded() {
        let secret_aa = crate::test_support::keys::secret_bytes();
        let secret_bb = crate::test_support::keys::secret_bytes();
        let staged =
            stage_identity_with_vaulted_keys_on(Network::Devnet, secret_aa, secret_bb).await;
        let mut rediscovered = staged
            .ctx
            .get_local_qualified_identity(&staged.id)
            .expect("read the staged identity")
            .expect("identity present");

        staged
            .ctx
            .delete_all_local_qualified_identities_in_devnet()
            .expect("wipe the devnet identities");

        let kv = staged.ctx.det_kv().expect("identity kv");
        assert!(
            staged
                .ctx
                .is_identity_unloaded(&kv, &staged.id.to_buffer())
                .expect("read the marker"),
            "the wipe must record each identity it cleared as unloaded",
        );
        assert!(
            !staged
                .ctx
                .store_discovered_identity(
                    &mut rediscovered,
                    &None,
                    DiscoveryIntent::Automatic,
                    crate::model::identity_balance::BalanceProvenance::Unobserved
                )
                .expect("a refusal is not an error"),
            "discovery must not restore what the wipe cleared",
        );
    }

    /// The By-Wallet search is the user typing an index and pressing Search, so
    /// it is a request for those identities — including one they unloaded
    /// earlier. Refusing it would leave the user with a search that silently
    /// finds nothing and no way to undo an unload.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_user_requested_search_loads_back_an_unloaded_identity() {
        let secret_aa = crate::test_support::keys::secret_bytes();
        let secret_bb = crate::test_support::keys::secret_bytes();
        let staged = stage_identity_with_vaulted_keys(secret_aa, secret_bb).await;
        let mut found = staged
            .ctx
            .get_local_qualified_identity(&staged.id)
            .expect("read the staged identity")
            .expect("identity present");

        staged
            .ctx
            .delete_local_qualified_identity(&staged.id)
            .expect("remove the identity");

        assert!(
            staged
                .ctx
                .store_discovered_identity(
                    &mut found,
                    &None,
                    DiscoveryIntent::UserRequested,
                    crate::model::identity_balance::BalanceProvenance::Unobserved
                )
                .expect("store"),
            "a search the user started must load the identity back",
        );

        let kv = staged.ctx.det_kv().expect("identity kv");
        assert!(
            !staged
                .ctx
                .is_identity_unloaded(&kv, &staged.id.to_buffer())
                .expect("read the marker"),
            "loading it back must retire the marker, or the next automatic pass \
             stops refreshing an identity the user has again",
        );
    }

    /// SEC-002 end to end: a stale plaintext key filed at the id the
    /// on-chain key uses is never destroyed. The first refresh keeps it and
    /// the save moves its bytes into the vault; the next refresh hands the
    /// slot to the on-chain key while the vault still holds the stale secret.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_stale_plaintext_key_survives_refreshes_and_yields_its_slot() {
        use crate::model::qualified_identity::encrypted_key_storage::WalletDerivationPath;
        use dash_sdk::dpp::identity::KeyID;
        use dash_sdk::dpp::key_wallet::bip32::DerivationPath;
        let secret_aa = crate::test_support::keys::secret_bytes();
        let secret_bb = crate::test_support::keys::secret_bytes();

        const KEY_ID: KeyID = 9;
        let stale_secret = crate::test_support::keys::secret_bytes();
        let staged = stage_identity_with_vaulted_keys(secret_aa, secret_bb).await;
        let id = staged.id.to_buffer();
        let placement = (PrivateKeyTarget::PrivateKeyOnMainIdentity, KEY_ID);
        let pv = PlatformVersion::latest();
        let stale = IdentityPublicKey::random_key(KEY_ID, Some(91), pv);
        let on_chain = IdentityPublicKey::random_key(KEY_ID, Some(92), pv);

        // A legacy blob still carrying the stale key as resident plaintext.
        let kv = staged.ctx.det_kv().expect("identity kv");
        let mut record = kv
            .get::<StoredQualifiedIdentity>(DetScope::Identity(&id), IDENTITY_KEY)
            .expect("read the stored record")
            .expect("record present");
        let mut legacy = staged
            .ctx
            .get_local_qualified_identity(&staged.id)
            .expect("read the staged identity")
            .expect("identity present");
        legacy.private_keys.insert_at(
            placement.clone(),
            (
                QualifiedIdentityPublicKey::from(stale.clone()),
                PrivateKeyData::Clear(stale_secret),
            ),
        );
        record.qi_bytes = legacy.to_bytes();
        kv.put(DetScope::Identity(&id), IDENTITY_KEY, &record)
            .expect("write the legacy blob");

        let rebuild = || {
            let mut rebuilt = legacy.clone();
            let mut keys = KeyStorage::default();
            keys.insert_at(
                placement.clone(),
                (
                    QualifiedIdentityPublicKey::from(on_chain.clone()),
                    PrivateKeyData::AtWalletDerivationPath(WalletDerivationPath {
                        wallet_seed_hash: [0x02; 32],
                        derivation_path: DerivationPath::from(vec![]),
                    }),
                ),
            );
            rebuilt.private_keys = keys;
            rebuilt
        };
        let vault = IdentityKeyView::new(&staged.store, id);

        staged
            .ctx
            .store_discovered_identity(
                &mut rebuild(),
                &None,
                DiscoveryIntent::Automatic,
                crate::model::identity_balance::BalanceProvenance::Unobserved,
            )
            .expect("first refresh");
        let after_first = staged
            .ctx
            .get_local_qualified_identity(&staged.id)
            .expect("read back")
            .expect("identity present");
        assert!(
            matches!(
                after_first.private_keys.entry_at(&placement),
                Some((key, PrivateKeyData::InVault)) if key.identity_public_key == stale
            ),
            "the first refresh keeps the stale key and saves it to the vault"
        );

        staged
            .ctx
            .store_discovered_identity(
                &mut rebuild(),
                &None,
                DiscoveryIntent::Automatic,
                crate::model::identity_balance::BalanceProvenance::Unobserved,
            )
            .expect("second refresh");
        let after_second = staged
            .ctx
            .get_local_qualified_identity(&staged.id)
            .expect("read back")
            .expect("identity present");
        assert!(
            after_second
                .private_keys
                .candidates(&on_chain)
                .next()
                .is_some(),
            "the second refresh hands the slot to the on-chain key"
        );
        assert_eq!(
            vault
                .get(&placement.0, KEY_ID)
                .expect("read the vault")
                .map(|secret| *secret),
            Some(stale_secret),
            "the stale secret is still recoverable from the vault"
        );
    }

    /// A discovery merge that would leave a password-protected identity with
    /// resident plaintext fails closed: the keyless vault write is refused
    /// with the refresh-worded `IdentityRefreshBlockedByPartialProtection`
    /// (SEC-003), the stored record is left
    /// byte-for-byte untouched, and the plaintext key lands nowhere.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_discovery_merge_with_plaintext_on_a_protected_identity_is_refused() {
        use crate::wallet_backend::secret_seam::SecretScheme;
        use platform_wallet_storage::secrets::SecretString;
        let secret_aa = crate::test_support::keys::secret_bytes();
        let secret_bb = crate::test_support::keys::secret_bytes();

        let staged = stage_identity_with_vaulted_keys(secret_aa, secret_bb).await;
        let id = staged.id.to_buffer();
        // Seal one stored key Tier-2, so the identity is password-protected.
        IdentityKeyView::new(&staged.store, id)
            .store_protected(
                &PrivateKeyTarget::PrivateKeyOnMainIdentity,
                1,
                &secret_aa,
                &SecretString::new("identity-password-xx"),
            )
            .expect("seal a stored key Tier-2");
        let kv = staged.ctx.det_kv().expect("identity kv");
        let read_blob = || {
            kv.get::<StoredQualifiedIdentity>(DetScope::Identity(&id), IDENTITY_KEY)
                .expect("read the stored record")
                .expect("record present")
                .qi_bytes
        };
        let before = read_blob();

        // The rebuild carries a resident plaintext key the merge keeps.
        let mut rediscovered = staged
            .ctx
            .get_local_qualified_identity(&staged.id)
            .expect("read the staged identity")
            .expect("identity present");
        let plaintext = IdentityPublicKey::random_key(9, Some(9), PlatformVersion::latest());
        rediscovered.private_keys.insert_at(
            (PrivateKeyTarget::PrivateKeyOnMainIdentity, plaintext.id()),
            (
                QualifiedIdentityPublicKey::from(plaintext.clone()),
                PrivateKeyData::Clear(crate::test_support::keys::secret_bytes()),
            ),
        );

        let err = staged
            .ctx
            .store_discovered_identity(
                &mut rediscovered,
                &None,
                DiscoveryIntent::Automatic,
                crate::model::identity_balance::BalanceProvenance::Unobserved,
            )
            .expect_err("a mixed-protection merge must fail closed");

        assert!(
            matches!(
                err,
                TaskError::IdentityRefreshBlockedByPartialProtection { identity_id }
                    if identity_id == staged.id
            ),
            "expected IdentityRefreshBlockedByPartialProtection, got {err:?}"
        );
        assert_eq!(
            read_blob(),
            before,
            "the refused merge must leave the stored record untouched"
        );
        assert_eq!(
            IdentityKeyView::new(&staged.store, id)
                .scheme(&PrivateKeyTarget::PrivateKeyOnMainIdentity, plaintext.id())
                .expect("read the vault scheme"),
            SecretScheme::Absent,
            "the plaintext key must not land in the vault keyless",
        );
    }

    /// The chokepoint guard, reached through the ordinary update path rather
    /// than through discovery: every fund-moving task (top-up, transfer,
    /// withdrawal, add-key, DPNS registration) holds a `QualifiedIdentity` it
    /// read earlier and writes it back when the chain work finishes. A removal
    /// landing in that window would otherwise re-create the record — a zombie
    /// identity, listed on every screen, whose private keys are already gone.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_update_cannot_resurrect_an_identity_the_user_unloaded() {
        let secret_aa = crate::test_support::keys::secret_bytes();
        let secret_bb = crate::test_support::keys::secret_bytes();
        let staged = stage_identity_with_vaulted_keys(secret_aa, secret_bb).await;
        // The snapshot a task in flight is holding.
        let stale = staged
            .ctx
            .get_local_qualified_identity(&staged.id)
            .expect("read the staged identity")
            .expect("identity present");

        staged
            .ctx
            .delete_local_qualified_identity(&staged.id)
            .expect("remove the identity");

        staged
            .ctx
            .update_local_qualified_identity(&stale)
            .expect("declining is a completion, not an error");

        assert!(
            staged
                .ctx
                .stored_identity_blob(&staged.id)
                .expect("read the blob")
                .is_none(),
            "an update must not re-create the record of an unloaded identity",
        );
        assert!(
            !staged
                .ctx
                .local_identity_ids()
                .expect("read the roster")
                .contains(&staged.id),
            "and must not put it back on the roster, which is what authorizes the \
             vault-cleanup sweep to destroy its keys",
        );
    }

    /// The guard is narrow on purpose. Creating a record for an absent identity
    /// is a real service to a caller repairing a lost roster entry, and only an
    /// unload marker withdraws it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_update_still_creates_a_record_for_an_identity_never_unloaded() {
        let secret_aa = crate::test_support::keys::secret_bytes();
        let secret_bb = crate::test_support::keys::secret_bytes();
        let staged = stage_identity_with_vaulted_keys(secret_aa, secret_bb).await;
        let identity = staged
            .ctx
            .get_local_qualified_identity(&staged.id)
            .expect("read the staged identity")
            .expect("identity present");

        // Gone from storage without ever being unloaded — the shape a lost
        // write or an interrupted migration leaves behind.
        let kv = staged.ctx.det_kv().expect("identity kv");
        let id = staged.id.to_buffer();
        kv.delete(DetScope::Identity(&id), IDENTITY_KEY)
            .expect("drop the record");
        index_remove_identity(&kv, &id).expect("delist the identity");

        staged
            .ctx
            .update_local_qualified_identity(&identity)
            .expect("store the identity");

        assert!(
            staged
                .ctx
                .local_identity_ids()
                .expect("read the roster")
                .contains(&staged.id),
            "with no unload marker, an update must still restore the record",
        );
    }

    /// Off the roster but never unloaded — an insert that stopped between its
    /// blob write and its roster add — is not a removal: its vault keys are
    /// live, so a refresh must merge them, not replace them.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_refresh_keeps_the_keys_of_an_unlisted_identity_never_unloaded() {
        let secret_aa = crate::test_support::keys::secret_bytes();
        let secret_bb = crate::test_support::keys::secret_bytes();
        let staged = stage_identity_with_vaulted_keys(secret_aa, secret_bb).await;
        let stored = staged
            .ctx
            .get_local_qualified_identity(&staged.id)
            .expect("read the staged identity")
            .expect("identity present");
        let stored_keys = stored.private_keys.keys_set();
        assert!(!stored_keys.is_empty(), "fixture: the identity holds keys");

        let kv = staged.ctx.det_kv().expect("identity kv");
        index_remove_identity(&kv, &staged.id.to_buffer()).expect("delist the identity");

        let mut rebuilt = stored.clone();
        rebuilt.private_keys = KeyStorage::default();
        assert!(
            staged
                .ctx
                .store_discovered_identity(
                    &mut rebuilt,
                    &None,
                    DiscoveryIntent::Automatic,
                    crate::model::identity_balance::BalanceProvenance::Unobserved
                )
                .expect("store"),
        );

        let after = staged
            .ctx
            .get_local_qualified_identity(&staged.id)
            .expect("read back")
            .expect("identity present");
        assert_eq!(
            after.private_keys.keys_set(),
            stored_keys,
            "every stored key survives the refresh, so no vault secret is orphaned"
        );
    }

    /// R2: the chokepoint guard must ask the roster, not the blob.
    ///
    /// `purge_identity_scope` is documented as three independent k/v writes,
    /// and it runs *after* `index_remove_identity`. So a removal that stops
    /// between them — its first delete failing, or the process ending — leaves
    /// the identity delisted with its blob still on disk. A stale snapshot
    /// written back then finds `existing` present, sails past a guard keyed on
    /// blob presence, and calls `index_add_identity`: the identity is back on
    /// the roster after its removal was reported complete, and the boot sweep
    /// reads that roster entry as authority to spare its keys.
    ///
    /// Roster membership is the authority this PR already established for
    /// exactly this question. The guard has to use it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_stale_update_cannot_relist_an_identity_whose_purge_did_not_finish() {
        let secret_aa = crate::test_support::keys::secret_bytes();
        let secret_bb = crate::test_support::keys::secret_bytes();
        let staged = stage_identity_with_vaulted_keys(secret_aa, secret_bb).await;
        // The snapshot an in-flight task is holding across its chain round-trip.
        let stale = staged
            .ctx
            .get_local_qualified_identity(&staged.id)
            .expect("read the staged identity")
            .expect("identity present");

        // The removal reaches its point of no return and stops there: marker
        // written, identity delisted, blob not yet purged. Built by calling the
        // same steps in the same order `delete_local_qualified_identity` does,
        // because no failure has to be injected for this state to be reachable
        // — the three purge writes are not atomic and the code says so.
        let kv = staged.ctx.det_kv().expect("identity kv");
        let id = staged.id.to_buffer();
        staged
            .ctx
            .mark_identity_unloaded(&kv, &id)
            .expect("record the unload");
        index_remove_identity(&kv, &id).expect("delist the identity");

        assert!(
            staged
                .ctx
                .stored_identity_blob(&staged.id)
                .expect("read the blob")
                .is_some(),
            "precondition: the blob outlives the delisting, which is what makes a \
             blob-presence check answer the wrong question"
        );
        assert!(
            !staged
                .ctx
                .is_identity_listed(&staged.id)
                .expect("read the roster"),
            "precondition: the identity is already delisted"
        );

        staged
            .ctx
            .update_local_qualified_identity(&stale)
            .expect("declining is a completion, not an error");

        assert!(
            !staged
                .ctx
                .is_identity_listed(&staged.id)
                .expect("read the roster"),
            "a stale write must not put a removed identity back on the roster — the \
             boot sweep reads that entry as proof the identity is live and spares \
             the keys the removal was meant to destroy"
        );
    }

    /// The other side of the same predicate. A removal that fails *before*
    /// delisting leaves a marker on an identity that is still on the roster and
    /// still on every screen — its removal never happened. That identity's
    /// ordinary work must keep working: a balance refresh after a failed unload
    /// attempt is not a resurrection.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_marker_on_a_still_listed_identity_does_not_block_its_ordinary_writes() {
        let secret_aa = crate::test_support::keys::secret_bytes();
        let secret_bb = crate::test_support::keys::secret_bytes();
        let staged = stage_identity_with_vaulted_keys(secret_aa, secret_bb).await;
        let identity = staged
            .ctx
            .get_local_qualified_identity(&staged.id)
            .expect("read the staged identity")
            .expect("identity present");

        // The shape a removal that failed at its delisting step leaves behind:
        // marked, but never delisted.
        let kv = staged.ctx.det_kv().expect("identity kv");
        staged
            .ctx
            .mark_identity_unloaded(&kv, &staged.id.to_buffer())
            .expect("record the unload");

        staged
            .ctx
            .update_local_qualified_identity(&identity)
            .expect("store the identity");

        assert!(
            staged
                .ctx
                .is_identity_listed(&staged.id)
                .expect("read the roster"),
            "an identity whose removal never got as far as delisting must keep \
             working, marker or not"
        );
        assert!(
            staged
                .ctx
                .stored_identity_blob(&staged.id)
                .expect("read the blob")
                .is_some(),
            "and its record must still be written"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn removing_an_identity_clears_its_dashpay_overlays() {
        let secret_11 = crate::test_support::keys::secret_bytes();
        let secret_22 = crate::test_support::keys::secret_bytes();
        const ADDRESS: &str = "yTb47qEBpNmgXvYYsHEN4nh8yJwa5iC4Cs";

        let staged = stage_identity_with_vaulted_keys(secret_11, secret_22).await;
        let backend = staged.ctx.wallet_backend().expect("wallet backend");
        let owner = staged.id;
        let contact = Identifier::from([0x51; 32]);
        let bystander = Identifier::from([0x52; 32]);

        for who in [owner, bystander] {
            backend.dashpay_mark_blocked(&who, &contact).unwrap();
            backend.dashpay_mark_declined(&who, &contact).unwrap();
            backend.dashpay_mark_withdrawn(&who, &contact).unwrap();
            backend
                .dashpay_set_private_info(
                    &who,
                    &contact,
                    &crate::model::dashpay::ContactPrivateInfo {
                        nickname: "Bob".into(),
                        notes: "poker night".into(),
                        is_hidden: false,
                    },
                )
                .unwrap();
            backend
                .dashpay_set_address_mapping(&who, ADDRESS, &contact, 3)
                .unwrap();
        }

        let owner_buf = owner.to_buffer();
        let kv = backend.kv();
        assert!(
            !kv.list(DetScope::Identity(&owner_buf), Some("det:dashpay:"))
                .unwrap()
                .is_empty(),
            "precondition: the owner has DashPay overlays before the removal"
        );

        staged
            .ctx
            .delete_local_qualified_identity(&owner)
            .expect("remove the identity");

        assert!(
            kv.list(DetScope::Identity(&owner_buf), Some("det:dashpay:"))
                .unwrap()
                .is_empty(),
            "no DashPay overlay may survive under a removed identity"
        );
        assert!(
            backend
                .dashpay_get_address_mapping(&owner, ADDRESS)
                .unwrap()
                .is_none(),
            "the Global reverse address map needs its own owner-scoped sweep"
        );
        assert!(
            backend.dashpay_is_declined(&bystander, &contact),
            "another owner's markers must survive"
        );
        assert!(
            backend
                .dashpay_get_private_info(&bystander, &contact)
                .unwrap()
                .is_some(),
            "another owner's private memo must survive"
        );
        assert!(
            backend
                .dashpay_get_address_mapping(&bystander, ADDRESS)
                .unwrap()
                .is_some(),
            "another owner's address mapping must survive"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn removing_an_identity_forgets_its_token_list_state() {
        use crate::ui::tokens::tokens_screen::IdentityTokenIdentifier;
        let secret_33 = crate::test_support::keys::secret_bytes();
        let secret_44 = crate::test_support::keys::secret_bytes();

        let staged = stage_identity_with_vaulted_keys(secret_33, secret_44).await;
        let owner = staged.id;
        let bystander = Identifier::from([0x62; 32]);
        let token = Identifier::from([0x71; 32]);

        let removed_pair = IdentityTokenIdentifier {
            identity_id: owner,
            token_id: token,
        };
        let kept_pair = IdentityTokenIdentifier {
            identity_id: bystander,
            token_id: token,
        };
        staged
            .ctx
            .mark_token_balance_untracked(removed_pair)
            .unwrap();
        staged.ctx.mark_token_balance_untracked(kept_pair).unwrap();
        staged
            .ctx
            .save_token_order(vec![(token, owner), (token, bystander)])
            .unwrap();

        staged
            .ctx
            .delete_local_qualified_identity(&owner)
            .expect("remove the identity");

        let untracked = staged.ctx.untracked_token_balances().unwrap();
        assert!(
            !untracked.contains(&removed_pair),
            "a removed identity's dismissal must not survive"
        );
        assert!(
            untracked.contains(&kept_pair),
            "another identity's dismissal of the same token must survive"
        );
        assert_eq!(
            staged.ctx.load_token_order().unwrap(),
            vec![(token, bystander)],
            "the saved ordering keeps every entry except the removed identity's"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn removal_recovery_clears_sidecars_after_delisting_failure() {
        let secret_33 = crate::test_support::keys::secret_bytes();
        let secret_44 = crate::test_support::keys::secret_bytes();
        let staged = stage_identity_with_vaulted_keys(secret_33, secret_44).await;
        let backend = staged.ctx.wallet_backend().unwrap();
        let kv = backend.kv();
        let owner = staged.id;
        let bystander = Identifier::from([0x62; 32]);
        let contact = Identifier::from([0x71; 32]);
        for identity in [owner, bystander] {
            backend.dashpay_mark_declined(&identity, &contact).unwrap();
            backend
                .dashpay_set_address_mapping(&identity, "address", &contact, 3)
                .unwrap();
            staged
                .ctx
                .mark_token_balance_untracked(
                    crate::ui::tokens::tokens_screen::IdentityTokenIdentifier {
                        identity_id: identity,
                        token_id: contact,
                    },
                )
                .unwrap();
        }
        staged
            .ctx
            .save_token_order(vec![(contact, owner), (contact, bystander)])
            .unwrap();
        fail_removals_after_delisting(&staged.ctx);
        assert!(staged.ctx.delete_local_qualified_identity(&owner).is_err());
        assert!(!staged.ctx.is_identity_listed(&owner).unwrap());

        staged.ctx.resume_pending_vault_cleanups();

        assert!(!backend.dashpay_is_declined(&owner, &contact));
        assert!(
            backend
                .dashpay_get_address_mapping(&owner, "address")
                .unwrap()
                .is_none()
        );
        assert!(backend.dashpay_is_declined(&bystander, &contact));
        assert!(
            backend
                .dashpay_get_address_mapping(&bystander, "address")
                .unwrap()
                .is_some()
        );
        let untracked = staged.ctx.untracked_token_balances().unwrap();
        assert_eq!(untracked.len(), 1);
        assert_eq!(untracked.iter().next().unwrap().identity_id, bystander);
        assert_eq!(
            staged.ctx.load_token_order().unwrap(),
            vec![(contact, bystander)]
        );
        assert!(
            kv.list(DetScope::Global, Some(VAULT_CLEANUP_PENDING_PREFIX))
                .unwrap()
                .is_empty()
        );
        backend.shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn username_cleanup_failure_is_hidden_and_retried_without_skipping_vault_cleanup() {
        use crate::model::dpns_usernames::{RequestPhase, UsernameRequest};
        let secret_33 = crate::test_support::keys::secret_bytes();
        let secret_44 = crate::test_support::keys::secret_bytes();
        let staged = stage_identity_with_vaulted_keys(secret_33, secret_44).await;
        let kv = staged.ctx.det_kv().unwrap();
        let failing = kv.failing_store();
        staged
            .ctx
            .set_det_kv_override_for_test(DetKv::from_store(failing.clone()));
        let mut request = UsernameRequest::submitted(
            "Alice",
            100,
            crate::model::dpns::contest_durations(
                staged.ctx.network,
                staged.ctx.platform_version(),
            ),
            None,
        );
        request.phase = RequestPhase::Won;
        staged
            .ctx
            .store_username_requests(&staged.id, vec![request])
            .unwrap();
        failing.fail_next_deletes_containing("det:username_requests:", 2);
        let cleanup = staged
            .ctx
            .delete_local_qualified_identity_with_outcome(&staged.id)
            .unwrap();
        assert!(cleanup.is_incomplete());
        assert!(!staged.ctx.is_identity_listed(&staged.id).unwrap());
        let view = IdentityKeyView::new(&staged.store, staged.id.to_buffer());
        for key in [1, 2] {
            assert!(
                view.get(&PrivateKeyTarget::PrivateKeyOnMainIdentity, key)
                    .unwrap()
                    .is_none()
            );
        }
        assert!(staged.ctx.username_requests_for(&staged.id).is_empty());
        assert!(!staged.ctx.username_requests_need_refresh());
        staged.ctx.refresh_pending_dpns_usernames().unwrap();
        assert!(staged.ctx.username_requests_for(&staged.id).is_empty());
        assert!(!staged.ctx.username_requests_need_refresh());
        staged.ctx.resume_pending_vault_cleanups();
        assert!(
            !kv.list(DetScope::Global, Some(VAULT_CLEANUP_PENDING_PREFIX))
                .unwrap()
                .is_empty()
        );
        staged.ctx.resume_pending_vault_cleanups();
        assert!(
            kv.list(DetScope::Global, Some("det:username_requests:"))
                .unwrap()
                .is_empty()
        );
        assert!(
            kv.list(DetScope::Global, Some(VAULT_CLEANUP_PENDING_PREFIX))
                .unwrap()
                .is_empty()
        );
        staged.ctx.wallet_backend().unwrap().shutdown().await;
    }

    /// An unreadable voting journal must not keep an identity's keys on the
    /// device. Removal still delists the identity and deletes its keys; the
    /// retained manifest makes startup recovery cancel its votes once the
    /// journal can be read again.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn identity_removal_deletes_keys_when_the_vote_journal_is_unreadable() {
        let secret_33 = crate::test_support::keys::secret_bytes();
        let secret_44 = crate::test_support::keys::secret_bytes();
        let staged = stage_identity_with_vaulted_keys(secret_33, secret_44).await;
        let kv = staged.ctx.det_kv().unwrap();
        let failing = kv.failing_store();
        staged
            .ctx
            .set_det_kv_override_for_test(DetKv::from_store(failing.clone()));
        let mut scheduled =
            scheduled_operation(staged.id, 7, "unreadable", DpnsVoteTargetStatus::Scheduled);
        staged
            .ctx
            .insert_dpns_vote_operation(&mut scheduled, None)
            .unwrap();

        failing.fail_next_gets_containing("det:dpns_vote_operation:v2:", 1);
        let cleanup = staged
            .ctx
            .delete_local_qualified_identity_with_outcome(&staged.id)
            .expect("an unreadable vote journal must not block identity removal");

        assert!(
            cleanup.is_incomplete(),
            "the vote cancellation is still owed"
        );
        assert!(!staged.ctx.is_identity_listed(&staged.id).unwrap());
        let view = IdentityKeyView::new(&staged.store, staged.id.to_buffer());
        for key in [1, 2] {
            assert!(
                view.get(&PrivateKeyTarget::PrivateKeyOnMainIdentity, key)
                    .unwrap()
                    .is_none(),
                "key {key} must be deleted even though the journal could not be read"
            );
        }
        assert!(
            !kv.list(DetScope::Global, Some(VAULT_CLEANUP_PENDING_PREFIX))
                .unwrap()
                .is_empty(),
            "the manifest is kept so recovery retries the cancellation"
        );

        // The journal reads again at the next start.
        staged.ctx.resume_pending_vault_cleanups();
        assert_eq!(
            staged
                .ctx
                .dpns_vote_operation(scheduled.id)
                .unwrap()
                .unwrap()
                .targets[0]
                .status,
            DpnsVoteTargetStatus::Cancelled
        );
        assert!(
            kv.list(DetScope::Global, Some(VAULT_CLEANUP_PENDING_PREFIX))
                .unwrap()
                .is_empty()
        );
        staged.ctx.wallet_backend().unwrap().shutdown().await;
    }

    /// Store one bare identity of `identity_type` whose id repeats `byte`.
    fn insert_bare_identity(ctx: &AppContext, byte: u8, identity_type: IdentityType) {
        let mut qi = crate::context::test_support::bare_user_identity(
            Identifier::from([byte; 32]),
            ctx.network,
        );
        qi.identity_type = identity_type;
        ctx.insert_local_qualified_identity(&qi, &None)
            .expect("store the identity");
    }

    /// A filtered load refreshes the prompt copy of the identities it read and
    /// keeps every other stored identity's, so a password prompt for one of
    /// those still shows its name and hint.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_filtered_load_keeps_other_identities_prompt_copy() {
        use crate::model::qualified_identity::identity_meta::IdentityMeta;

        let (ctx, _store, _dir, _events) = staged_context().await;
        // Insert in reverse ID order so the stored roster is not already sorted.
        for (byte, identity_type, label, hint) in [
            (0x72, IdentityType::Masternode, "My masternode", "node hint"),
            (0x71, IdentityType::User, "alice.dash", "user hint"),
        ] {
            let mut qi = crate::context::test_support::bare_user_identity(
                Identifier::from([byte; 32]),
                ctx.network,
            );
            qi.identity_type = identity_type;
            if identity_type == IdentityType::User {
                qi.dpns_names.push(DPNSNameInfo {
                    name: label.to_string(),
                    acquired_at: 0,
                });
            } else {
                qi.alias = Some(label.to_string());
            }
            ctx.insert_local_qualified_identity(&qi, &None)
                .expect("store the identity");
            ctx.wallet_backend()
                .unwrap()
                .identity_meta()
                .set(
                    ctx.network,
                    &[byte; 32],
                    &IdentityMeta {
                        password_hint: Some(hint.to_string()),
                    },
                )
                .expect("store the password hint");
        }
        let prompts = ctx.wallet_backend().unwrap().secret_access();

        ctx.load_local_voting_identities()
            .expect("masternode-only load");
        ctx.load_local_user_identities().expect("user-only load");
        assert!(prompts.identity_prompt_meta(&[0x71; 32]).is_some());
        let masternode = prompts
            .identity_prompt_meta(&[0x72; 32])
            .expect("a user-only load must keep the masternode's prompt copy");
        assert_eq!(masternode.alias.as_deref(), Some("My masternode"));
        assert_eq!(masternode.password_hint.as_deref(), Some("node hint"));

        ctx.load_local_voting_identities()
            .expect("masternode-only load");
        let user = prompts
            .identity_prompt_meta(&[0x71; 32])
            .expect("a masternode-only load must keep the user identity's prompt copy");
        assert_eq!(user.alias.as_deref(), Some("alice.dash"));
        assert_eq!(user.password_hint.as_deref(), Some("user hint"));
        ctx.wallet_backend().unwrap().shutdown().await;
    }

    /// An identity that leaves the roster leaves the prompt index too: at once
    /// when it is removed, and at the next load when something else delisted it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_removed_identity_drops_out_of_the_prompt_index() {
        let (ctx, _store, _dir, _events) = staged_context().await;
        for byte in [0x81, 0x82, 0x83] {
            insert_bare_identity(&ctx, byte, IdentityType::User);
        }
        ctx.load_local_user_identities()
            .expect("list every identity");
        let prompts = ctx.wallet_backend().unwrap().secret_access();

        ctx.delete_local_qualified_identity(&Identifier::from([0x81; 32]))
            .expect("remove the identity");
        assert!(
            prompts.identity_prompt_meta(&[0x81; 32]).is_none(),
            "a removed identity must leave the prompt index at once"
        );

        ctx.remove_local_qualified_identity_from_index_only(&Identifier::from([0x82; 32]))
            .expect("delist the identity");
        ctx.load_local_voting_identities()
            .expect("a load of other identities");
        assert!(
            prompts.identity_prompt_meta(&[0x82; 32]).is_none(),
            "a delisted identity must leave the prompt index at the next load"
        );
        assert!(prompts.identity_prompt_meta(&[0x83; 32]).is_some());
        ctx.wallet_backend().unwrap().shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn removal_recovery_retains_manifest_until_sidecars_succeed() {
        let secret_33 = crate::test_support::keys::secret_bytes();
        let secret_44 = crate::test_support::keys::secret_bytes();
        let staged = stage_identity_with_vaulted_keys(secret_33, secret_44).await;
        let kv = staged.ctx.det_kv().unwrap();
        kv.put(DetScope::Global, "det:token_order:v1", &"invalid ordering")
            .unwrap();
        assert!(matches!(
            staged.ctx.delete_local_qualified_identity(&staged.id),
            Err(TaskError::IdentitySidecarCleanupIncomplete)
        ));
        assert!(
            !kv.list(DetScope::Global, Some(VAULT_CLEANUP_PENDING_PREFIX))
                .unwrap()
                .is_empty()
        );
        staged.ctx.resume_pending_vault_cleanups();
        assert!(
            !kv.list(DetScope::Global, Some(VAULT_CLEANUP_PENDING_PREFIX))
                .unwrap()
                .is_empty()
        );
        kv.delete(DetScope::Global, "det:token_order:v1").unwrap();
        staged.ctx.resume_pending_vault_cleanups();
        assert!(
            kv.list(DetScope::Global, Some(VAULT_CLEANUP_PENDING_PREFIX))
                .unwrap()
                .is_empty()
        );
        staged.ctx.wallet_backend().unwrap().shutdown().await;
    }
}
