use crate::backend_task::error::TaskError;
use crate::model::qualified_identity::PrivateKeyTarget;
use crate::model::qualified_identity::qualified_identity_public_key::QualifiedIdentityPublicKey;
use crate::model::wallet::{Wallet, WalletSeedHash};
use bincode::de::{BorrowDecoder, Decoder};
use bincode::enc::Encoder;
use bincode::error::{DecodeError, EncodeError};
use bincode::{BorrowDecode, Decode, Encode};
use dash_sdk::dashcore_rpc::dashcore::Network;
use dash_sdk::dpp::identity::identity_public_key::accessors::v0::IdentityPublicKeyGettersV0;
use dash_sdk::dpp::identity::{KeyID, Purpose, SecurityLevel};
use dash_sdk::dpp::key_wallet::bip32::{ChildIndex, ChildNumber, DerivationPath};
use dash_sdk::platform::IdentityPublicKey;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::sync::{Arc, RwLock};
use zeroize::Zeroizing;

/// A resolved private key paired with its public-key metadata. The key bytes
/// are held in [`Zeroizing`] so they are wiped when the resolver's result is
/// dropped.
pub type ResolvedPrivateKey = (QualifiedIdentityPublicKey, Zeroizing<[u8; 32]>);

/// Whether a `stored` public half is the same key as the `live` one, ignoring
/// only the fields Platform lets move after the key is added.
///
/// Every identifying field of an `IdentityPublicKey` is immutable once the key
/// is added. The exceptions are state, not identity: disabling a key rewrites
/// `disabled_at`, and an `IdentityKeyLimitsUpdate` (protocol version 14) raises
/// a V1 key's `total_budget` and moves its `expires_at` later. The stored copy
/// is a snapshot taken when the private half was saved, so plain `==` stops
/// matching as soon as any of those move, and a key this device demonstrably
/// holds gets reported as missing.
///
/// Comparing only the id and the key material would fix that and open a worse
/// hole the other way. A main identity's voting key and a linked voter identity's
/// key can carry identical `data` under the same `id`, leaving `purpose` as the
/// only thing telling them apart — and a lookup that conflates them can hand out,
/// or delete, material the requested key does not own. So this excludes the
/// fields that legitimately move and nothing else.
///
/// Whether a key has a budget and whether it has an expiry is identity too: a
/// limit can only be raised, never added or removed, so that shape is fixed for
/// the key's life. The key version is not — upstream writes a V1 key without
/// limits as V0 — so a V0 key and a limit-less V1 key with the same fields are
/// the same key.
// TODO(dashpay/platform#6294): use rs-dpp's `IdentityPublicKey::is_same_key`
// once it exists.
pub(crate) fn same_key(stored: &IdentityPublicKey, live: &IdentityPublicKey) -> bool {
    key_identity(stored) == key_identity(live)
}

/// The fields of `key` that identify it: everything except the state Platform
/// lets move (see [`same_key`]).
///
/// Destructured exhaustively, and without `..`, on purpose: a field added
/// upstream must break this build rather than be silently ignored. A new field
/// that distinguishes two keys would otherwise leave [`same_key`] reporting a
/// match where there is none — which is how one key's private material ends up
/// attributed to another. Whoever adds it decides here whether it identifies a
/// key or, like `disabled_at`, only describes its state.
fn key_identity(key: &IdentityPublicKey) -> KeyIdentity<'_> {
    use dash_sdk::dpp::identity::identity_public_key::v0::IdentityPublicKeyV0;
    use dash_sdk::dpp::identity::identity_public_key::v1::IdentityPublicKeyV1;

    match key {
        IdentityPublicKey::V0(IdentityPublicKeyV0 {
            id,
            purpose,
            security_level,
            contract_bounds,
            key_type,
            read_only,
            data,
            // Moves when the key is disabled; the stored snapshot predates that.
            disabled_at: _,
        }) => KeyIdentity {
            id: *id,
            purpose: *purpose,
            security_level: *security_level,
            contract_bounds: contract_bounds.as_ref(),
            key_type: *key_type,
            read_only: *read_only,
            data: data.as_slice(),
            has_budget: false,
            has_expiry: false,
        },
        IdentityPublicKey::V1(IdentityPublicKeyV1 {
            id,
            purpose,
            security_level,
            contract_bounds,
            key_type,
            read_only,
            data,
            // Moves when the key is disabled.
            disabled_at: _,
            // The amounts move with `IdentityKeyLimitsUpdate`; only whether the
            // key has each limit is fixed.
            total_budget,
            expires_at,
        }) => KeyIdentity {
            id: *id,
            purpose: *purpose,
            security_level: *security_level,
            contract_bounds: contract_bounds.as_ref(),
            key_type: *key_type,
            read_only: *read_only,
            data: data.as_slice(),
            has_budget: total_budget.is_some(),
            has_expiry: expires_at.is_some(),
        },
    }
}

/// The identifying fields of an identity public key, whatever its version.
#[derive(PartialEq, Eq)]
struct KeyIdentity<'a> {
    id: KeyID,
    purpose: Purpose,
    security_level: SecurityLevel,
    contract_bounds:
        Option<&'a dash_sdk::dpp::identity::identity_public_key::contract_bounds::ContractBounds>,
    key_type: dash_sdk::dpp::identity::KeyType,
    read_only: bool,
    data: &'a [u8],
    has_budget: bool,
    has_expiry: bool,
}

/// A `(target, key_id)` map key paired with the raw 32-byte private key the
/// migration must store in the vault — see
/// [`KeyStorage::take_plaintext_for_vault`]. Bytes are [`Zeroizing`].
pub type VaultBoundKey = ((PrivateKeyTarget, KeyID), Zeroizing<[u8; 32]>);

#[derive(Debug, Clone, PartialEq)]
pub struct WalletDerivationPath {
    pub(crate) wallet_seed_hash: WalletSeedHash,
    pub(crate) derivation_path: DerivationPath,
}

impl Encode for WalletDerivationPath {
    fn encode<E: Encoder>(&self, encoder: &mut E) -> Result<(), EncodeError> {
        // Encode `wallet_seed_hash`
        self.wallet_seed_hash.encode(encoder)?;

        // Encode the length of the `DerivationPath`
        self.derivation_path.len().encode(encoder)?;

        // Encode each `ChildNumber` in the `DerivationPath`
        for child in &self.derivation_path {
            match child {
                ChildNumber::Normal(index) => {
                    0u8.encode(encoder)?; // Discriminant for Normal
                    index.get().encode(encoder)?;
                }
                ChildNumber::Hardened(index) => {
                    1u8.encode(encoder)?; // Discriminant for Hardened
                    index.get().encode(encoder)?;
                }
                ChildNumber::Normal256(index) => {
                    2u8.encode(encoder)?; // Discriminant for Normal256
                    index.encode(encoder)?;
                }
                ChildNumber::Hardened256(index) => {
                    3u8.encode(encoder)?; // Discriminant for Hardened256
                    index.encode(encoder)?;
                }
            }
        }

        Ok(())
    }
}

impl<C> Decode<C> for WalletDerivationPath {
    fn decode<D: Decoder<Context = C>>(decoder: &mut D) -> Result<Self, DecodeError> {
        // Decode `wallet_seed_hash`
        let wallet_seed_hash = WalletSeedHash::decode(decoder)?;

        // Decode the length of the `DerivationPath`
        let path_len = usize::decode(decoder)?;

        // Decode each `ChildNumber` in the `DerivationPath`
        let mut path = Vec::with_capacity(path_len);
        for _ in 0..path_len {
            let discriminant = u8::decode(decoder)?;
            let child_number = match discriminant {
                0 | 1 => {
                    let index = ChildIndex::new(u32::decode(decoder)?)
                        .map_err(|error| DecodeError::OtherString(error.to_string()))?;
                    ChildNumber::from_idx(index, discriminant == 1)
                }
                2 => ChildNumber::Normal256(<[u8; 32]>::decode(decoder)?),
                3 => ChildNumber::Hardened256(<[u8; 32]>::decode(decoder)?),
                _ => return Err(DecodeError::OtherString("Invalid ChildNumber type".into())),
            };
            path.push(child_number);
        }

        let derivation_path = DerivationPath::from(path);
        Ok(Self {
            wallet_seed_hash,
            derivation_path,
        })
    }
}

impl<'de, C> BorrowDecode<'de, C> for WalletDerivationPath {
    fn borrow_decode<D: BorrowDecoder<'de, Context = C>>(
        decoder: &mut D,
    ) -> Result<Self, DecodeError> {
        Self::decode(decoder)
    }
}

#[derive(Clone, Encode, Decode, PartialEq)]
pub enum PrivateKeyData {
    AlwaysClear([u8; 32]), // This is for keys that are MEDIUM security level
    Clear([u8; 32]),
    Encrypted(Vec<u8>),
    AtWalletDerivationPath(WalletDerivationPath),
    /// The key's raw bytes live in the secret vault, fetched per-use through
    /// the seam — never resident in this blob. A permanent in-memory
    /// placeholder: the resolver reads the vault at sign time keyed by the
    /// identity scope + the `(target, key_id)` BTreeMap key, so this variant
    /// carries no bytes.
    ///
    /// Appended at the highest bincode index so blobs written before it
    /// (discriminants 0–3) still decode unchanged (TS-RESID-02).
    InVault,
}

impl fmt::Debug for PrivateKeyData {
    /// Redacting `Debug`: never prints raw plaintext private-key bytes.
    ///
    /// The `Clear`/`AlwaysClear` variants hold raw identity private keys, so
    /// each is rendered as the variant name plus a SHA-256 fingerprint (for
    /// distinguishing keys in logs) and the byte length — never the key
    /// itself. `Encrypted` prints its length only. `KeyStorage`,
    /// `QualifiedIdentity`, and everything else that derives `Debug` delegate
    /// here, so redacting once protects the whole chain.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PrivateKeyData::Clear(data) => f
                .debug_tuple("Clear")
                .field(&format_args!("fingerprint={}", fingerprint(data)))
                .finish(),
            PrivateKeyData::AlwaysClear(data) => f
                .debug_tuple("AlwaysClear")
                .field(&format_args!("fingerprint={}", fingerprint(data)))
                .finish(),
            PrivateKeyData::Encrypted(data) => f
                .debug_tuple("Encrypted")
                .field(&format_args!("{} bytes", data.len()))
                .finish(),
            PrivateKeyData::AtWalletDerivationPath(path) => {
                f.debug_tuple("AtWalletDerivationPath").field(path).finish()
            }
            PrivateKeyData::InVault => f.debug_tuple("InVault").finish(),
        }
    }
}

/// Non-reversible fingerprint of secret key bytes for redacted `Debug`:
/// the first 8 bytes of their SHA-256, hex-encoded. Lets two distinct keys
/// be told apart in logs without exposing either.
fn fingerprint(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(bytes);
    hex::encode(&digest[..8])
}

impl fmt::Display for PrivateKeyData {
    /// Redacting `Display`: mirrors the `Debug` impl and never prints raw
    /// plaintext private-key bytes for the `Clear`/`AlwaysClear` variants.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PrivateKeyData::Clear(data) => {
                write!(f, "Clear(fingerprint={})", fingerprint(data))
            }
            PrivateKeyData::Encrypted(data) => {
                write!(f, "Encrypted({} bytes)", data.len())
            }
            PrivateKeyData::AlwaysClear(data) => {
                write!(f, "AlwaysClear(fingerprint={})", fingerprint(data))
            }
            PrivateKeyData::AtWalletDerivationPath(WalletDerivationPath {
                wallet_seed_hash: wallet_seed,
                derivation_path,
            }) => {
                write!(
                    f,
                    "AtWalletDerivationPath({}/{})",
                    hex::encode(wallet_seed),
                    derivation_path
                )
            }
            PrivateKeyData::InVault => write!(f, "InVault"),
        }
    }
}

/// Every private half this install holds for one identity, keyed by the store it
/// is filed under and the key's id.
///
/// The map is private on purpose. Which store a key is filed under is not
/// something a caller should be deriving for itself — that is what produced a
/// saved key no signing path could find — so reads go through
/// [`candidates`](Self::candidates), which selects on key material.
///
/// Every accessor that *names* a placement is `pub(crate)`, so the callers that
/// legitimately know one stay enumerable: the loader folding a previously-loaded
/// record into a fresh one, and legacy recovery, which is *about* the placements
/// an old blob recorded. [`insert_at`](Self::insert_at) and
/// [`entry_at`](Self::entry_at) have no production caller left at all and are
/// `#[cfg(test)]`. What stays `pub` cannot quietly file a key wrongly: the
/// target-blind enumerators, [`insert_non_encrypted`](Self::insert_non_encrypted),
/// which refuses an occupied slot, and the whole-map `From` conversions, where
/// the map's own keys are the placements.
// TODO(placement-named-pub-surface): the narrowing above is overstated — several
// pub methods still take a caller-named placement (get_resolve_local,
// get_resolve_with_seed, get_cloned_private_key_data_and_wallet_info,
// mark_in_vault, is_in_vault, public_key_for, wallet_seed_hash_for), and
// mark_in_vault zeroizes the occupant with no same_key guard. Narrow them to
// pub(crate) or guard them, then align this rustdoc and restore design.md §7's
// stronger claim (§8 tracks this residual).
#[derive(Debug, Encode, Decode, Clone, PartialEq, Default)]
pub struct KeyStorage {
    private_keys: BTreeMap<(PrivateKeyTarget, KeyID), (QualifiedIdentityPublicKey, PrivateKeyData)>,
}

impl From<BTreeMap<(PrivateKeyTarget, KeyID), (QualifiedIdentityPublicKey, PrivateKeyData)>>
    for KeyStorage
{
    fn from(
        value: BTreeMap<(PrivateKeyTarget, KeyID), (QualifiedIdentityPublicKey, PrivateKeyData)>,
    ) -> Self {
        Self {
            private_keys: value,
        }
    }
}

impl KeyStorage {
    /// Canonicalize valid compressed public keys saved in legacy HASH160 snapshots.
    pub(crate) fn normalize_legacy_hash160_keys(&mut self) -> bool {
        use dash_sdk::dpp::dashcore::PublicKey;
        use dash_sdk::dpp::identity::KeyType;

        let mut changed = false;
        for (qualified, _) in self.private_keys.values_mut() {
            let IdentityPublicKey::V0(key) = &mut qualified.identity_public_key else {
                continue;
            };
            if key.key_type != KeyType::ECDSA_HASH160 || key.data.len() != 33 {
                continue;
            }
            if let Ok(public) = PublicKey::from_slice(key.data.as_slice()) {
                key.data = public.pubkey_hash().to_byte_array().to_vec().into();
                changed = true;
            }
        }
        changed
    }
}

impl From<BTreeMap<(PrivateKeyTarget, KeyID), (QualifiedIdentityPublicKey, [u8; 32])>>
    for KeyStorage
{
    fn from(
        value: BTreeMap<(PrivateKeyTarget, KeyID), (QualifiedIdentityPublicKey, [u8; 32])>,
    ) -> Self {
        Self {
            private_keys: value
                .into_iter()
                .map(|(key, (qualified_identity_public_key, clear_key))| {
                    if qualified_identity_public_key
                        .identity_public_key
                        .security_level()
                        == SecurityLevel::MEDIUM
                    {
                        (
                            key,
                            (
                                qualified_identity_public_key,
                                PrivateKeyData::AlwaysClear(clear_key),
                            ),
                        )
                    } else {
                        (
                            key,
                            (
                                qualified_identity_public_key,
                                PrivateKeyData::Clear(clear_key),
                            ),
                        )
                    }
                })
                .collect(),
        }
    }
}

impl From<BTreeMap<(PrivateKeyTarget, KeyID), (QualifiedIdentityPublicKey, WalletDerivationPath)>>
    for KeyStorage
{
    fn from(
        value: BTreeMap<
            (PrivateKeyTarget, KeyID),
            (QualifiedIdentityPublicKey, WalletDerivationPath),
        >,
    ) -> Self {
        Self {
            private_keys: value
                .into_iter()
                .map(
                    |(key, (qualified_identity_public_key, wallet_derivation_path))| {
                        (
                            key,
                            (
                                qualified_identity_public_key,
                                PrivateKeyData::AtWalletDerivationPath(wallet_derivation_path),
                            ),
                        )
                    },
                )
                .collect(),
        }
    }
}

impl KeyStorage {
    /// Seed-free resolution for keys that carry their own plaintext
    /// ([`PrivateKeyData::Clear`] / [`PrivateKeyData::AlwaysClear`]).
    ///
    /// `Ok(None)` when the key is absent. Errors for keys that need a secret to
    /// resolve ([`PrivateKeyData::Encrypted`], wallet-derived
    /// [`PrivateKeyData::AtWalletDerivationPath`]); wallet-derived keys go
    /// through the JIT chokepoint via
    /// [`get_resolve_with_seed`](Self::get_resolve_with_seed), gated by
    /// [`wallet_seed_hash_for`](Self::wallet_seed_hash_for). Never reads a
    /// wallet's parked seed.
    pub fn get_resolve_local(
        &self,
        key: &(PrivateKeyTarget, KeyID),
    ) -> Result<Option<ResolvedPrivateKey>, String> {
        self.private_keys
            .get(key)
            .map(
                |(qualified_identity_public_key_data, private_key_data)| match private_key_data {
                    PrivateKeyData::AlwaysClear(clear) | PrivateKeyData::Clear(clear) => Ok((
                        qualified_identity_public_key_data.clone(),
                        Zeroizing::new(*clear),
                    )),
                    PrivateKeyData::Encrypted(_) => {
                        Err("Key is encrypted, please enter password".to_string())
                    }
                    PrivateKeyData::AtWalletDerivationPath(_) => {
                        Err("Key is not resolved, please unlock the wallet".to_string())
                    }
                    PrivateKeyData::InVault => {
                        Err("Key is stored securely, resolve it through the vault".to_string())
                    }
                },
            )
            .transpose()
    }

    /// The wallet seed hash a key would derive from, or `None` for keys that
    /// carry their own plaintext ([`PrivateKeyData::Clear`] /
    /// [`PrivateKeyData::AlwaysClear`]) or are still encrypted.
    ///
    /// Pure, secret-free probe: an async caller uses it to decide whether to
    /// open a [`with_secret`](crate::wallet_backend::SecretAccess::with_secret)
    /// scope at all, so [`get_resolve_with_seed`](Self::get_resolve_with_seed)
    /// only prompts for genuinely wallet-derived keys.
    pub fn wallet_seed_hash_for(&self, key: &(PrivateKeyTarget, KeyID)) -> Option<WalletSeedHash> {
        match self.private_keys.get(key) {
            Some((_, PrivateKeyData::AtWalletDerivationPath(wdp))) => Some(wdp.wallet_seed_hash),
            _ => None,
        }
    }

    /// Seed-as-parameter resolver, the JIT counterpart of
    /// [`get_resolve_local`](Self::get_resolve_local).
    ///
    /// For a [`PrivateKeyData::AtWalletDerivationPath`] key, derives from the
    /// `seed` borrowed by the caller (resolved once through the JIT chokepoint
    /// for the key's wallet seed hash — see
    /// [`wallet_seed_hash_for`](Self::wallet_seed_hash_for)) instead of reading
    /// the wallet's parked seed. Plaintext-carrying variants
    /// ([`PrivateKeyData::Clear`] / [`PrivateKeyData::AlwaysClear`]) defer to
    /// `get_resolve_local` and ignore the seed. The derivation path, network,
    /// and resulting key are unchanged — only the seed source differs.
    pub fn get_resolve_with_seed(
        &self,
        key: &(PrivateKeyTarget, KeyID),
        wallets: &[Arc<RwLock<Wallet>>],
        seed: &[u8; 64],
        network: Network,
    ) -> Result<Option<ResolvedPrivateKey>, String> {
        match self.private_keys.get(key) {
            None => Ok(None),
            Some((
                qualified_identity_public_key_data,
                PrivateKeyData::AtWalletDerivationPath(WalletDerivationPath {
                    wallet_seed_hash,
                    derivation_path,
                }),
            )) => {
                let derived_key = Wallet::derive_private_key_in_arc_rw_lock_slice_with_seed(
                    wallets,
                    *wallet_seed_hash,
                    seed,
                    derivation_path,
                    network,
                )
                .map_err(|e| e.to_string())?
                .ok_or(format!(
                    "Wallet for key at derivation path {} not present, we have {} wallets",
                    derivation_path,
                    wallets.len()
                ))?;
                Ok(Some((
                    qualified_identity_public_key_data.clone(),
                    derived_key,
                )))
            }
            // Plaintext-carrying / encrypted variants need no seed.
            Some(_) => self.get_resolve_local(key),
        }
    }

    pub fn get_cloned_private_key_data_and_wallet_info(
        &self,
        key: &(PrivateKeyTarget, KeyID),
    ) -> Option<(PrivateKeyData, Option<WalletDerivationPath>)> {
        self.private_keys
            .get(key)
            .map(|(qualified_identity_public_key_data, private_key_data)| {
                (
                    private_key_data.clone(),
                    qualified_identity_public_key_data
                        .in_wallet_at_derivation_path
                        .clone(),
                )
            })
    }

    pub fn find_master_key(&self) -> Option<&QualifiedIdentityPublicKey> {
        self.private_keys
            .values()
            .find(|(public_key, _)| {
                public_key.identity_public_key.purpose() == Purpose::AUTHENTICATION
                    && public_key.identity_public_key.security_level() == SecurityLevel::MASTER
            })
            .map(|(public_key, _)| public_key)
    }

    pub(crate) fn has(&self, key: &(PrivateKeyTarget, KeyID)) -> bool {
        self.private_keys.contains_key(key)
    }

    /// Every map key whose stored public half *is* `key`, in
    /// [`PROBE_ORDER`](crate::model::qualified_identity::key_placement::PROBE_ORDER).
    ///
    /// This is how a read finds a private half. It probes each store at `key`'s
    /// own id and keeps only entries [`same_key`] accepts, so it finds the key
    /// wherever an older build filed it and never returns a different key that
    /// merely shares the id — the voter and main id spaces overlap, so matching
    /// on the id alone is what lets a delete land on the wrong key.
    ///
    /// Three `BTreeMap` probes, not a scan. Yields more than one entry only when
    /// the same key is genuinely filed under several stores; a caller that needs
    /// bytes should take the first that *resolves* rather than the first that
    /// matches, since a match can name a vault placeholder whose secret is gone
    /// (see
    /// [`resolve_private_key_bytes`](crate::model::qualified_identity::QualifiedIdentity::resolve_private_key_bytes)).
    pub fn candidates<'a>(
        &'a self,
        key: &'a IdentityPublicKey,
    ) -> impl Iterator<Item = (PrivateKeyTarget, KeyID)> + 'a {
        let key_id = key.id();
        crate::model::qualified_identity::key_placement::PROBE_ORDER
            .iter()
            .filter_map(move |target| {
                let map_key = (target.clone(), key_id);
                let (stored, _) = self.private_keys.get(&map_key)?;
                same_key(&stored.identity_public_key, key).then_some(map_key)
            })
    }

    /// The placement a synchronous caller should name for `key`: the first
    /// candidate whose bytes are resident, or the first candidate at all.
    ///
    /// [`candidates`](Self::candidates) can name a [`PrivateKeyData::InVault`]
    /// placeholder ahead of an entry that carries its own material. Resolving
    /// bytes is the honest way to choose between them, but that is async and a
    /// UI frame cannot await, so this picks the placement whose material is
    /// visible without opening the vault and falls back to the first match when
    /// none is. Every synchronous site shares this one rule, so the placement a
    /// screen names and the material it displays can never come from two
    /// different stores.
    pub fn first_live_candidate(
        &self,
        key: &IdentityPublicKey,
    ) -> Option<(PrivateKeyTarget, KeyID)> {
        // Two lazy passes rather than one collected Vec: this runs per key per
        // frame, and the fallback re-probe costs at most three map reads.
        self.candidates(key)
            .find(|placement| !self.is_in_vault(placement))
            .or_else(|| self.candidates(key).next())
    }

    /// What this identity holds for `key` — its stored [`PrivateKeyData`] and
    /// the wallet derivation info recorded with it — taken from the placement
    /// [`first_live_candidate`](Self::first_live_candidate) names.
    ///
    /// Clones the entry, so it copies raw key bytes for a plaintext-carrying
    /// key: call it when the material is actually needed, not to answer whether
    /// a key is held.
    pub fn held_private_key_data(
        &self,
        key: &IdentityPublicKey,
    ) -> Option<(PrivateKeyData, Option<WalletDerivationPath>)> {
        let placement = self.first_live_candidate(key)?;
        self.get_cloned_private_key_data_and_wallet_info(&placement)
    }

    /// The wallet derivation path `key` is filed at, under any placement.
    ///
    /// A typed probe, not a liveness one: it answers "is this a wallet-derived
    /// key, and from which wallet", so a key filed under two placements where
    /// the first is not wallet-derived still finds its wallet.
    pub fn wallet_derived_at(&self, key: &IdentityPublicKey) -> Option<&WalletDerivationPath> {
        self.candidates(key)
            .find_map(|placement| match self.private_keys.get(&placement) {
                Some((_, PrivateKeyData::AtWalletDerivationPath(path))) => Some(path),
                _ => None,
            })
    }

    /// Returns all stored key identifiers.
    pub fn keys_set(&self) -> BTreeSet<(PrivateKeyTarget, KeyID)> {
        self.private_keys.keys().cloned().collect()
    }

    /// How many private halves are held.
    pub fn len(&self) -> usize {
        self.private_keys.len()
    }

    /// Whether no private half is held at all.
    pub fn is_empty(&self) -> bool {
        self.private_keys.is_empty()
    }

    /// Every entry, keyed by placement. Target-blind, for callers that need to
    /// walk the whole store rather than find one key.
    pub fn iter(
        &self,
    ) -> impl Iterator<
        Item = (
            &(PrivateKeyTarget, KeyID),
            &(QualifiedIdentityPublicKey, PrivateKeyData),
        ),
    > {
        self.private_keys.iter()
    }

    /// Every stored entry, without its placement. Target-blind, for callers
    /// asking about the keys themselves rather than where they are filed.
    pub fn values(&self) -> impl Iterator<Item = &(QualifiedIdentityPublicKey, PrivateKeyData)> {
        self.private_keys.values()
    }

    /// The stored entry at exactly `key`, if any.
    ///
    /// Names a placement directly, so it answers "is *this* slot occupied", not
    /// "where is this key". Prefer [`candidates`](Self::candidates) for the
    /// latter: this cannot tell a key from a different one sharing its id.
    pub(crate) fn entry_at(
        &self,
        key: &(PrivateKeyTarget, KeyID),
    ) -> Option<&(QualifiedIdentityPublicKey, PrivateKeyData)> {
        self.private_keys.get(key)
    }

    /// Store `value` at exactly `key`, replacing whatever was there.
    ///
    /// For callers that know a placement structurally — a loader walking the
    /// identity list it read a key from, or legacy recovery restoring an entry
    /// to the placement the old blob recorded. A caller that has to *choose* one
    /// for new material asks
    /// [`QualifiedIdentity::placement_of`](crate::model::qualified_identity::QualifiedIdentity::placement_of),
    /// unless construction already fixes it: `add_key_to_identity` mints its key
    /// at `max_id + 1` on the main identity, so only the main store can hold it.
    #[cfg(test)]
    pub(crate) fn insert_at(
        &mut self,
        key: (PrivateKeyTarget, KeyID),
        value: (QualifiedIdentityPublicKey, PrivateKeyData),
    ) -> Option<(QualifiedIdentityPublicKey, PrivateKeyData)> {
        self.private_keys.insert(key, value)
    }

    /// Store `value` at `key` only if nothing is there — the merge-preserving
    /// write. Used when folding a previously-loaded record into a fresh one, so
    /// a key the new load did not resupply is kept rather than dropped, and one
    /// it did resupply is not overwritten with the stale copy.
    pub(crate) fn insert_if_absent(
        &mut self,
        key: (PrivateKeyTarget, KeyID),
        value: (QualifiedIdentityPublicKey, PrivateKeyData),
    ) {
        self.private_keys.entry(key).or_insert(value);
    }

    /// Fold a stored record's keys into this freshly rebuilt, wallet-only key
    /// set, so a rebuild never drops a key it did not recreate.
    ///
    /// A wallet rescan (discovery, "load from wallet") only knows the keys it
    /// can derive; everything else on the stored record — a pasted or
    /// generated key, a Tier-1 or password-protected Tier-2 vault key — would
    /// vanish if the rebuild replaced the record, orphaning its vault secret.
    ///
    /// Per placement:
    /// - absent from the rebuild → the stored entry is kept;
    /// - present in both → the stored entry wins, unless it is itself only a
    ///   wallet derivation path, which the rebuild refreshes. A held private
    ///   half (`Clear`, `AlwaysClear`, `Encrypted`, `InVault`) is therefore
    ///   never replaced by a derivation path: no protection downgrade, and the
    ///   vault secret stays referenced. Its public key is still refreshed from
    ///   the rebuild, so an on-chain disable or raised limit is not pinned
    ///   stale, and a missing wallet path is taken from the rebuild.
    ///
    /// A held stored entry whose public key differs from the rebuild's
    /// (on-chain) key at the same id is a stale local entry, such as a
    /// `max_id + 1` saved but never broadcast while a different key took that
    /// id elsewhere. `KeyStorage` has one slot per placement, so the stale
    /// entry and the on-chain key cannot both be filed there. The stale half
    /// authorizes nothing at that id on-chain, but it may be the only copy of
    /// its secret, and this merge never destroys secret material:
    /// - `InVault`: the rebuild takes the slot, so the on-chain key stays
    ///   usable (SEC-002). The secret stays in the vault under the same label,
    ///   and the placement is still in [`keys_set`](Self::keys_set), so
    ///   protection changes and identity removal still reach it.
    /// - `Clear`, `AlwaysClear`, `Encrypted`: the blob holds the only copy, so
    ///   the stale entry keeps the slot for now. The Keys screen lists it as
    ///   a saved key on none of the identity's lists, where it can be copied
    ///   or removed. Saving the record moves `Clear`/`AlwaysClear` bytes into
    ///   the vault, so the next refresh takes the `InVault` path and hands the
    ///   slot to the on-chain key.
    pub(crate) fn retain_local_keys_from(&mut self, stored: KeyStorage) {
        for (placement, mut entry) in stored.private_keys {
            let rebuilt = self.private_keys.get(&placement);
            if rebuilt.is_some() && matches!(entry.1, PrivateKeyData::AtWalletDerivationPath(_)) {
                // Only a derivation path: the rebuild's fresher one wins.
                continue;
            }
            if let Some((on_chain, _)) = rebuilt {
                if !same_key(&entry.0.identity_public_key, &on_chain.identity_public_key) {
                    if matches!(entry.1, PrivateKeyData::InVault) {
                        tracing::warn!(
                            target = "model::qualified_identity",
                            key_id = placement.1,
                            "A saved private key differs from the identity's key with the same id; the identity's key takes the slot and the saved secret stays in the vault",
                        );
                        continue;
                    }
                    tracing::warn!(
                        target = "model::qualified_identity",
                        key_id = placement.1,
                        "A saved private key differs from the identity's key with the same id; it is kept until it is saved to the vault, since this device holds no other copy",
                    );
                    self.private_keys.insert(placement, entry);
                    continue;
                }
                // Same key: keep the held private half, but take the
                // rebuild's public key (only the key's state can differ) and the
                // wallet path it found for a key imported before the wallet.
                entry.0.identity_public_key = on_chain.identity_public_key.clone();
                if entry.0.in_wallet_at_derivation_path.is_none() {
                    entry.0.in_wallet_at_derivation_path =
                        on_chain.in_wallet_at_derivation_path.clone();
                }
            }
            self.private_keys.insert(placement, entry);
        }
    }

    /// Consume the store, yielding every entry with its placement.
    pub fn into_entries(
        self,
    ) -> impl Iterator<
        Item = (
            (PrivateKeyTarget, KeyID),
            (QualifiedIdentityPublicKey, PrivateKeyData),
        ),
    > {
        self.private_keys.into_iter()
    }

    /// Remove the entry at exactly `key`, returning it if it was there.
    ///
    /// Removing *a key* rather than a slot means removing every placement that
    /// holds it — see [`candidates`](Self::candidates), which selects on key
    /// material so a removal cannot land on a different key sharing the id.
    pub(crate) fn remove_at(
        &mut self,
        key: &(PrivateKeyTarget, KeyID),
    ) -> Option<(QualifiedIdentityPublicKey, PrivateKeyData)> {
        self.private_keys.remove(key)
    }

    pub fn identity_public_keys(&self) -> Vec<(&PrivateKeyTarget, &QualifiedIdentityPublicKey)> {
        self.private_keys
            .iter()
            .map(|((target, _), (key, _))| (target, key))
            .collect()
    }

    /// File a key's plaintext private half at exactly `key`, replacing that
    /// key's own earlier entry if it has one.
    ///
    /// A `MEDIUM`-security key is stored as [`PrivateKeyData::AlwaysClear`],
    /// anything else as [`PrivateKeyData::Clear`].
    ///
    /// # Errors
    ///
    /// [`TaskError::IdentityKeySlotOccupied`] when the slot holds a *different*
    /// key — one [`same_key`] rejects. The voter and main id spaces overlap, so
    /// a slot can legitimately belong to another key, whose private half is
    /// often the only copy there is; taking the slot would destroy it silently.
    pub fn insert_non_encrypted(
        &mut self,
        key: (PrivateKeyTarget, KeyID),
        value: (QualifiedIdentityPublicKey, [u8; 32]),
    ) -> Result<(), TaskError> {
        let (public_key, private_key_bytes) = value;
        if let Some((occupant, _)) = self.private_keys.get(&key)
            && !same_key(
                &occupant.identity_public_key,
                &public_key.identity_public_key,
            )
        {
            return Err(TaskError::IdentityKeySlotOccupied);
        }

        let data = match public_key.identity_public_key.security_level() {
            SecurityLevel::MEDIUM => PrivateKeyData::AlwaysClear(private_key_bytes),
            _ => PrivateKeyData::Clear(private_key_bytes),
        };
        self.private_keys.insert(key, (public_key, data));
        Ok(())
    }

    /// File a wallet-derived key at `key` as
    /// [`PrivateKeyData::AtWalletDerivationPath`] — no private bytes.
    ///
    /// Refuses with [`TaskError::IdentityKeySlotOccupied`] when the slot holds
    /// a *different* key, like [`insert_non_encrypted`](Self::insert_non_encrypted).
    /// When it already holds this same key (e.g. a wallet rescan filed it
    /// meanwhile) the stored entry is kept: it may hold the private half, and
    /// a derivation path must never replace one.
    pub fn insert_wallet_derived(
        &mut self,
        key: (PrivateKeyTarget, KeyID),
        public_key: QualifiedIdentityPublicKey,
        path: WalletDerivationPath,
    ) -> Result<(), TaskError> {
        match self.private_keys.get(&key) {
            Some((occupant, _))
                if !same_key(
                    &occupant.identity_public_key,
                    &public_key.identity_public_key,
                ) =>
            {
                Err(TaskError::IdentityKeySlotOccupied)
            }
            Some(_) => Ok(()),
            None => {
                self.private_keys.insert(
                    key,
                    (public_key, PrivateKeyData::AtWalletDerivationPath(path)),
                );
                Ok(())
            }
        }
    }

    /// Mark `key` as a vault placeholder ([`PrivateKeyData::InVault`]), wiping
    /// any resident plaintext bytes. Used after a freshly-added key has been
    /// sealed into the secret vault so the at-rest encode path stores
    /// no plaintext for it. Returns `true` if the key was present.
    pub fn mark_in_vault(&mut self, key: &(PrivateKeyTarget, KeyID)) -> bool {
        use zeroize::Zeroize;
        match self.private_keys.get_mut(key) {
            Some((_pub_key, data)) => {
                if let PrivateKeyData::Clear(bytes) | PrivateKeyData::AlwaysClear(bytes) = data {
                    bytes.zeroize();
                }
                *data = PrivateKeyData::InVault;
                true
            }
            None => false,
        }
    }

    /// Whether the key at `key` is a vault placeholder
    /// ([`PrivateKeyData::InVault`]) — its bytes live in the secret vault and
    /// are fetched per-use, never resident here.
    pub fn is_in_vault(&self, key: &(PrivateKeyTarget, KeyID)) -> bool {
        matches!(
            self.private_keys.get(key),
            Some((_, PrivateKeyData::InVault))
        )
    }

    /// The public-key metadata for `key`, regardless of how its private bytes
    /// are stored. Lets a vault-placeholder key still surface its public key
    /// for display and signing-key selection without touching the secret.
    pub fn public_key_for(
        &self,
        key: &(PrivateKeyTarget, KeyID),
    ) -> Option<&QualifiedIdentityPublicKey> {
        self.private_keys.get(key).map(|(pub_key, _)| pub_key)
    }

    /// Whether any key still carries resident plaintext bytes
    /// ([`PrivateKeyData::Clear`] / [`PrivateKeyData::AlwaysClear`]) that
    /// [`Self::take_plaintext_for_vault`] would move into the vault. A cheap,
    /// non-mutating probe so callers can skip a full `KeyStorage` clone when
    /// there is nothing to migrate (the steady-state, already-`InVault` case).
    pub fn has_plaintext_for_vault(&self) -> bool {
        self.private_keys.values().any(|(_, data)| {
            matches!(
                data,
                PrivateKeyData::Clear(_) | PrivateKeyData::AlwaysClear(_)
            )
        })
    }

    /// Whether any key uses the legacy [`PrivateKeyData::Encrypted`] variant.
    ///
    /// `Encrypted` is **decode-only** — no current producer creates these keys
    /// in new installations. They cannot be migrated to the vault without the
    /// decryption password, so [`Self::take_plaintext_for_vault`] leaves them
    /// untouched. The protect-identity guard calls this to fail-closed: an
    /// `Encrypted` key has vault scheme `Absent` and would be silently skipped
    /// by the seal step, causing a false-protected report.
    // TODO: when a migration path for Encrypted keys is available,
    // replace this with a proper re-seal that moves them into the new password
    // envelope instead of blocking the protect operation.
    pub fn has_encrypted_legacy_keys(&self) -> bool {
        self.private_keys
            .values()
            .any(|(_, data)| matches!(data, PrivateKeyData::Encrypted(_)))
    }

    /// Rewrite every plaintext-carrying identity key
    /// ([`PrivateKeyData::Clear`] / [`PrivateKeyData::AlwaysClear`]) to an
    /// [`PrivateKeyData::InVault`] placeholder, returning the raw bytes that
    /// must be stored in the vault under each `(target, key_id)` BEFORE the
    /// blob is persisted (migration order: vault first, then blob rewrite).
    ///
    /// Wallet-derived ([`PrivateKeyData::AtWalletDerivationPath`]) and already
    /// vault-backed / encrypted keys are left untouched — they were never
    /// plaintext-at-rest.
    pub fn take_plaintext_for_vault(&mut self) -> Vec<VaultBoundKey> {
        use zeroize::Zeroize;
        let mut out = Vec::new();
        for (map_key, (_pub_key, data)) in self.private_keys.iter_mut() {
            let raw = match data {
                PrivateKeyData::Clear(bytes) | PrivateKeyData::AlwaysClear(bytes) => {
                    let raw = *bytes;
                    // Wipe the resident array before the `InVault` overwrite
                    // drops it — de-residenting the key is this fn's whole job.
                    bytes.zeroize();
                    raw
                }
                _ => continue,
            };
            out.push((map_key.clone(), Zeroizing::new(raw)));
            *data = PrivateKeyData::InVault;
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::qualified_identity::{IdentityStatus, IdentityType, QualifiedIdentity};
    use dash_sdk::dpp::identity::Identity;
    use dash_sdk::dpp::version::PlatformVersion;
    use dash_sdk::platform::{Identifier, IdentityPublicKey};
    use std::collections::BTreeMap;

    use crate::wallet_backend::leak_test_support::{assert_no_leak_bytes, distinctive_secret_32};

    #[test]
    fn wallet_derivation_path_preserves_legacy_bytes_and_rejects_invalid_indices() {
        let config = bincode::config::standard();
        let seed_hash = [0u8; 32];
        let index = (1u32 << 31) - 1;
        let wide = [0xfeu8; 32];
        let bytes = bincode::encode_to_vec(
            (
                seed_hash,
                4usize,
                (0u8, index),
                (1u8, index),
                (2u8, wide),
                (3u8, wide),
            ),
            config,
        )
        .unwrap();
        let (stored, consumed): (WalletDerivationPath, _) =
            bincode::decode_from_slice(&bytes, config).unwrap();
        assert_eq!(consumed, bytes.len());
        assert_eq!(
            stored.derivation_path.as_ref(),
            &[
                ChildNumber::Normal(ChildIndex::new(index).unwrap()),
                ChildNumber::Hardened(ChildIndex::new(index).unwrap()),
                ChildNumber::Normal256(wide),
                ChildNumber::Hardened256(wide),
            ]
        );
        assert_eq!(bincode::encode_to_vec(stored, config).unwrap(), bytes);

        for tag in [0u8, 1] {
            let malformed =
                bincode::encode_to_vec((seed_hash, 1usize, tag, 1u32 << 31), config).unwrap();
            assert!(
                bincode::decode_from_slice::<WalletDerivationPath, _>(&malformed, config).is_err()
            );
        }
    }

    #[test]
    fn legacy_hash160_normalization_preserves_key_identity_and_is_idempotent() {
        use dash_sdk::dpp::dashcore::PublicKey;
        use dash_sdk::dpp::identity::KeyType;

        let public = PublicKey::from_slice(
            &hex::decode("037a73e2f4ca866e238844256f04d6ec555c0d241f5cf5dbf890a771067a538915")
                .unwrap(),
        )
        .unwrap();
        let IdentityPublicKey::V0(mut legacy) =
            IdentityPublicKey::random_key(0, Some(1), PlatformVersion::latest())
        else {
            panic!("V0 key");
        };
        legacy.key_type = KeyType::ECDSA_HASH160;
        legacy.purpose = Purpose::AUTHENTICATION;
        legacy.data = public.to_bytes().into();
        let mut canonical = legacy.clone();
        canonical.data = public.pubkey_hash().to_byte_array().to_vec().into();
        let canonical = IdentityPublicKey::V0(canonical);
        let mut storage = KeyStorage::from(BTreeMap::from([(
            (PrivateKeyTarget::PrivateKeyOnMainIdentity, 0),
            (
                QualifiedIdentityPublicKey::from(IdentityPublicKey::V0(legacy)),
                PrivateKeyData::InVault,
            ),
        )]));
        assert!(storage.candidates(&canonical).next().is_none());
        assert!(storage.normalize_legacy_hash160_keys());
        assert_eq!(storage.candidates(&canonical).count(), 1);
        let (stored, secret) = storage.values().next().unwrap();
        assert_eq!(stored.identity_public_key, canonical);
        assert!(matches!(secret, PrivateKeyData::InVault));
        assert!(!storage.normalize_legacy_hash160_keys());
        let IdentityPublicKey::V0(mut different) = canonical else {
            unreachable!()
        };
        different.purpose = Purpose::TRANSFER;
        assert!(
            storage
                .candidates(&IdentityPublicKey::V0(different))
                .next()
                .is_none()
        );
    }

    #[test]
    fn legacy_hash160_normalization_leaves_other_and_malformed_keys_unchanged() {
        use dash_sdk::dpp::identity::KeyType;

        for (key_type, data) in [
            (KeyType::ECDSA_HASH160, vec![0; 33]),
            (KeyType::ECDSA_HASH160, vec![1; 20]),
            (
                KeyType::ECDSA_SECP256K1,
                hex::decode("037a73e2f4ca866e238844256f04d6ec555c0d241f5cf5dbf890a771067a538915")
                    .unwrap(),
            ),
        ] {
            let IdentityPublicKey::V0(mut key) =
                IdentityPublicKey::random_key(0, Some(1), PlatformVersion::latest())
            else {
                panic!("V0 key")
            };
            key.key_type = key_type;
            key.data = data.into();
            let mut storage = KeyStorage::from(BTreeMap::from([(
                (PrivateKeyTarget::PrivateKeyOnMainIdentity, 0),
                (
                    QualifiedIdentityPublicKey::from(IdentityPublicKey::V0(key)),
                    PrivateKeyData::InVault,
                ),
            )]));
            let original = storage.clone();
            assert!(!storage.normalize_legacy_hash160_keys());
            assert_eq!(storage, original);
        }
    }

    /// A random 32-byte secret. Delegates to the shared
    /// [`distinctive_secret_32`] so the seam / sidecar / QI-blob leak cases
    /// share one definition rather than forking it.
    fn distinctive_secret() -> [u8; 32] {
        distinctive_secret_32()
    }

    /// Assert `rendered` exposes the secret in none of the forms a sink could
    /// leak it. Thin wrapper over the shared [`assert_no_leak_bytes`] so the
    /// existing call sites keep their `&[u8; 32]` ergonomics.
    fn assert_no_leak(rendered: &str, secret: &[u8; 32], context: &str) {
        assert_no_leak_bytes(rendered, secret, context);
    }

    /// The redacting `Debug` (and `Display`) on `PrivateKeyData` must
    /// never emit raw plaintext private-key bytes, and that guarantee must hold
    /// transitively through the derived-`Debug` chain
    /// `QualifiedIdentity -> KeyStorage -> PrivateKeyData`.
    #[test]
    fn debug_output_never_leaks_plaintext_private_key() {
        let secret = distinctive_secret();

        // 1. The two raw-byte variants directly.
        for variant in [
            PrivateKeyData::Clear(secret),
            PrivateKeyData::AlwaysClear(secret),
        ] {
            assert_no_leak(&format!("{variant:?}"), &secret, "PrivateKeyData Debug");
            assert_no_leak(&format!("{variant}"), &secret, "PrivateKeyData Display");
        }

        // 2. Through KeyStorage, which derives Debug and holds the variant.
        let platform_version = PlatformVersion::latest();
        let public_key = IdentityPublicKey::random_key(0, Some(42), platform_version);
        let mut key_storage = KeyStorage::default();
        key_storage.private_keys.insert(
            (PrivateKeyTarget::PrivateKeyOnMainIdentity, public_key.id()),
            (
                QualifiedIdentityPublicKey::from(public_key),
                PrivateKeyData::Clear(secret),
            ),
        );
        assert_no_leak(&format!("{key_storage:?}"), &secret, "KeyStorage Debug");

        // 3. Through QualifiedIdentity, which derives Debug and holds KeyStorage.
        let identity = Identity::create_basic_identity(Identifier::default(), platform_version)
            .expect("basic identity");
        let qualified = QualifiedIdentity {
            identity,
            associated_voter_identity: None,
            associated_operator_identity: None,
            associated_owner_key_id: None,
            identity_type: IdentityType::User,
            alias: None,
            private_keys: key_storage,
            dpns_names: vec![],
            associated_wallets: BTreeMap::new(),
            secret_access: None,
            wallet_index: None,
            top_ups: BTreeMap::new(),
            status: IdentityStatus::PendingCreation,
            network: Network::Testnet,
        };
        assert_no_leak(
            &format!("{qualified:?}"),
            &secret,
            "QualifiedIdentity Debug",
        );
    }

    /// Helper: a `KeyStorage` carrying one `Clear` (HIGH) and one `AlwaysClear`
    /// (MEDIUM) plaintext key plus one `AtWalletDerivationPath` key, used by
    /// the migration / residency cases.
    fn storage_with_plaintext_and_derived(
        secret_high: [u8; 32],
        secret_medium: [u8; 32],
    ) -> KeyStorage {
        let pv = PlatformVersion::latest();
        let mut ks = KeyStorage::default();

        let high = IdentityPublicKey::random_key(1, Some(1), pv);
        ks.private_keys.insert(
            (PrivateKeyTarget::PrivateKeyOnMainIdentity, high.id()),
            (
                QualifiedIdentityPublicKey::from(high),
                PrivateKeyData::Clear(secret_high),
            ),
        );
        let medium = IdentityPublicKey::random_key(2, Some(2), pv);
        ks.private_keys.insert(
            (PrivateKeyTarget::PrivateKeyOnMainIdentity, medium.id()),
            (
                QualifiedIdentityPublicKey::from(medium),
                PrivateKeyData::AlwaysClear(secret_medium),
            ),
        );
        let derived = IdentityPublicKey::random_key(3, Some(3), pv);
        ks.private_keys.insert(
            (PrivateKeyTarget::PrivateKeyOnMainIdentity, derived.id()),
            (
                QualifiedIdentityPublicKey::from(derived),
                PrivateKeyData::AtWalletDerivationPath(WalletDerivationPath {
                    wallet_seed_hash: [0x07; 32],
                    derivation_path: DerivationPath::from(vec![]),
                }),
            ),
        );
        ks
    }

    /// TS-RESID-02 — a bincode blob written BEFORE `InVault` was appended
    /// (discriminants 0–3 only) still decodes into the extended enum, and the
    /// new highest-index variant round-trips. Guards the bincode-discriminant
    /// trap: appending at index 4 must not shift 0–3.
    #[test]
    fn ts_resid_02_old_blob_decodes_after_appending_in_vault() {
        let cfg = bincode::config::standard();
        // Each of the four pre-existing variants must round-trip unchanged.
        for original in [
            PrivateKeyData::AlwaysClear(crate::test_support::keys::secret_bytes()),
            PrivateKeyData::Clear(crate::test_support::keys::secret_bytes()),
            PrivateKeyData::Encrypted(vec![0x33; 48]),
            PrivateKeyData::AtWalletDerivationPath(WalletDerivationPath {
                wallet_seed_hash: [0x44; 32],
                derivation_path: DerivationPath::from(vec![]),
            }),
        ] {
            let bytes = bincode::encode_to_vec(&original, cfg).expect("encode");
            let (decoded, _): (PrivateKeyData, _) =
                bincode::decode_from_slice(&bytes, cfg).expect("decode old variant");
            assert!(
                decoded == original,
                "pre-InVault variant must decode unchanged"
            );
        }
        // The new variant round-trips too.
        let bytes = bincode::encode_to_vec(PrivateKeyData::InVault, cfg).expect("encode");
        let (decoded, _): (PrivateKeyData, _) =
            bincode::decode_from_slice(&bytes, cfg).expect("decode InVault");
        assert!(decoded == PrivateKeyData::InVault);
    }

    /// TS-RESID-01 / TS-NOLEAK-03 — after `take_plaintext_for_vault`, every
    /// plaintext-carrying key is an `InVault` placeholder (zero Clear /
    /// AlwaysClear remain), the wallet-derived key is untouched, and the
    /// returned raw bytes match the originals. The re-encoded blob leaks
    /// neither secret in hex nor decimal-array form.
    #[test]
    fn ts_resid_01_migration_leaves_only_in_vault_and_blob_has_no_plaintext() {
        let high = distinctive_secret_32();
        let mut medium = high;
        medium[0] ^= 0xFF; // distinct from `high`
        let mut ks = storage_with_plaintext_and_derived(high, medium);

        let taken = ks.take_plaintext_for_vault();
        assert_eq!(taken.len(), 2, "both plaintext keys are extracted");
        let taken_bytes: Vec<[u8; 32]> = taken.iter().map(|(_, b)| **b).collect();
        assert!(taken_bytes.contains(&high) && taken_bytes.contains(&medium));

        let mut in_vault = 0;
        let mut derived = 0;
        for (_, data) in ks.private_keys.values() {
            match data {
                PrivateKeyData::InVault => in_vault += 1,
                PrivateKeyData::AtWalletDerivationPath(_) => derived += 1,
                PrivateKeyData::Clear(_) | PrivateKeyData::AlwaysClear(_) => {
                    panic!("plaintext key survived migration")
                }
                PrivateKeyData::Encrypted(_) => {}
            }
        }
        assert_eq!(in_vault, 2, "both plaintext keys became InVault");
        assert_eq!(derived, 1, "wallet-derived key untouched");

        // The persisted blob carries InVault markers, never plaintext.
        let blob = bincode::encode_to_vec(&ks, bincode::config::standard()).expect("encode");
        let rendered = format!("{blob:?}");
        assert_no_leak_bytes(&rendered, &high, "migrated KeyStorage blob (high)");
        assert_no_leak_bytes(&rendered, &medium, "migrated KeyStorage blob (medium)");
    }

    const MAIN: PrivateKeyTarget = PrivateKeyTarget::PrivateKeyOnMainIdentity;

    /// A slot already holding a *different* key is not free. The voter and main
    /// id spaces overlap, so two keys sharing an id is an ordinary masternode
    /// shape — and overwriting the occupant destroys the only copy of its
    /// private half, in this map and in the vault it is the sole pointer to.
    #[test]
    fn a_different_key_cannot_take_an_occupied_slot() {
        let pv = PlatformVersion::latest();
        let occupant = IdentityPublicKey::random_key(0, Some(1), pv);
        let intruder = IdentityPublicKey::random_key(0, Some(2), pv);
        assert_ne!(
            occupant.data(),
            intruder.data(),
            "the fixture holds two distinct keys under one id"
        );

        let mut ks = KeyStorage::default();
        ks.insert_non_encrypted(
            (MAIN, 0),
            (
                QualifiedIdentityPublicKey::from(occupant),
                crate::test_support::keys::secret_bytes(),
            ),
        )
        .expect("an empty slot accepts the first key");
        let before = ks.entry_at(&(MAIN, 0)).cloned().expect("occupant stored");

        let refused = ks.insert_non_encrypted(
            (MAIN, 0),
            (
                QualifiedIdentityPublicKey::from(intruder),
                crate::test_support::keys::secret_bytes(),
            ),
        );

        assert!(
            matches!(refused, Err(TaskError::IdentityKeySlotOccupied)),
            "a foreign occupant must refuse the write, got {refused:?}"
        );
        assert_eq!(
            ks.entry_at(&(MAIN, 0)),
            Some(&before),
            "the occupant's entry survives the refused write unchanged"
        );
    }

    /// The refusal's remedy must be one the user can actually perform. The
    /// occupant is a *locally saved* private half, so removing it is the exit;
    /// a refresh updates published keys but evicts no local private half — and
    /// the backend add path has refetched the identity moments before this
    /// refusal fires, so advising a refresh there sends the user around a loop
    /// that recomputes the identical collision.
    #[test]
    fn the_occupied_slot_refusal_names_a_performable_remedy() {
        let message = TaskError::IdentityKeySlotOccupied.to_string();
        assert!(
            message.contains("remove its saved private key"),
            "the remedy is removing the occupant's local private half, got: {message}"
        );
        assert!(
            !message.contains("Refresh"),
            "refreshing cannot evict the occupying private half, got: {message}"
        );
    }

    /// Re-entering the same key at its own slot replaces it. The paste path
    /// relies on this to let a user correct a key already saved, rather than
    /// growing a second copy under another store.
    #[test]
    fn the_same_key_still_overwrites_itself() {
        let pv = PlatformVersion::latest();
        let key = IdentityPublicKey::random_key(0, Some(1), pv);
        let replacement = crate::test_support::keys::secret_bytes();
        let mut ks = KeyStorage::default();
        ks.insert_non_encrypted(
            (MAIN, 0),
            (
                QualifiedIdentityPublicKey::from(key.clone()),
                crate::test_support::keys::secret_bytes(),
            ),
        )
        .expect("an empty slot accepts the key");

        ks.insert_non_encrypted(
            (MAIN, 0),
            (QualifiedIdentityPublicKey::from(key), replacement),
        )
        .expect("a key may replace itself at its own slot");

        assert_eq!(ks.len(), 1, "replacing in place adds no second entry");
        match ks.entry_at(&(MAIN, 0)).expect("entry present") {
            (_, PrivateKeyData::Clear(bytes) | PrivateKeyData::AlwaysClear(bytes)) => {
                assert_eq!(bytes, &replacement, "the re-entered bytes replaced the old")
            }
            (_, other) => panic!("expected plaintext bytes, got {other:?}"),
        }
    }

    const VOTER: PrivateKeyTarget = PrivateKeyTarget::PrivateKeyOnVoterIdentity;

    /// `disabled_at` is the one field Platform lets move on a V0 key, so a key
    /// disabled on chain since its private half was saved must still match the
    /// stored snapshot — otherwise a key the device demonstrably
    /// holds is reported missing the moment it is retired.
    #[test]
    fn same_key_ignores_a_key_being_disabled() {
        use dash_sdk::dpp::identity::identity_public_key::accessors::v0::IdentityPublicKeySettersV0;

        let stored = IdentityPublicKey::random_key(0, Some(1), PlatformVersion::latest());
        let mut disabled_since = stored.clone();
        disabled_since.set_disabled_at(1_700_000_000);

        assert!(
            same_key(&stored, &disabled_since),
            "a snapshot taken before the key was disabled still names that key"
        );
        assert!(
            same_key(&disabled_since, &stored),
            "and the comparison does not depend on which side moved"
        );
    }

    /// Every other field identifies the key. `read_only` stands for the six:
    /// disagreeing on any of them makes this a different key, and treating it
    /// as the same one hands out or deletes material it does not own.
    #[test]
    fn same_key_rejects_a_disagreement_anywhere_else() {
        let stored = IdentityPublicKey::random_key(0, Some(1), PlatformVersion::latest());
        let IdentityPublicKey::V0(mut altered) = stored.clone() else {
            panic!("a random key without limits is a V0 key");
        };
        altered.read_only = !altered.read_only;

        assert!(
            !same_key(&stored, &IdentityPublicKey::V0(altered)),
            "a key differing outside disabled_at is not this key"
        );
    }

    /// A wallet-derived key fills an empty slot with its derivation path,
    /// leaves the same key's held private half alone, and refuses a slot a
    /// different key holds.
    #[test]
    fn a_wallet_derived_key_never_displaces_a_held_or_foreign_entry() {
        let pv = PlatformVersion::latest();
        let key = IdentityPublicKey::random_key(4, Some(41), pv);
        let foreign = IdentityPublicKey::random_key(4, Some(42), pv);
        let qualified = QualifiedIdentityPublicKey::from(key.clone());

        let mut empty = KeyStorage::default();
        empty
            .insert_wallet_derived((MAIN, 4), qualified.clone(), derivation_path(0x01))
            .expect("an empty slot takes the derived key");
        assert!(matches!(
            empty.entry_at(&(MAIN, 4)),
            Some((_, PrivateKeyData::AtWalletDerivationPath(path))) if *path == derivation_path(0x01)
        ));

        let held_secret = crate::test_support::keys::secret_bytes();
        let mut held = filed_under(&key, &[(MAIN, PrivateKeyData::Clear(held_secret))]);
        held.insert_wallet_derived((MAIN, 4), qualified.clone(), derivation_path(0x01))
            .expect("the same key is already filed");
        assert!(
            matches!(held.entry_at(&(MAIN, 4)), Some((_, PrivateKeyData::Clear(bytes))) if *bytes == held_secret),
            "a held private half is never replaced by a derivation path"
        );

        let mut occupied = filed_under(
            &foreign,
            &[(
                MAIN,
                PrivateKeyData::Clear(crate::test_support::keys::secret_bytes()),
            )],
        );
        assert!(matches!(
            occupied.insert_wallet_derived((MAIN, 4), qualified, derivation_path(0x01)),
            Err(TaskError::IdentityKeySlotOccupied)
        ));
    }

    /// A V1 key's budget and expiry are raised by `IdentityKeyLimitsUpdate`, so
    /// a snapshot taken before the raise still names the key.
    #[test]
    fn same_key_ignores_raised_limits() {
        let base = IdentityPublicKey::random_key(0, Some(1), PlatformVersion::latest());
        let stored = base.clone().with_limits(Some(1_000), Some(1_800_000));
        let raised = base.with_limits(Some(5_000), Some(9_000_000));

        assert!(same_key(&stored, &raised), "raised limits keep the key");
        assert!(same_key(&raised, &stored), "in either direction");
    }

    /// A limited key is disabled the same way any other key is, and the state
    /// it carries is no more identifying for having limits beside it.
    #[test]
    fn same_key_ignores_a_limited_key_being_disabled() {
        use dash_sdk::dpp::identity::identity_public_key::accessors::v0::IdentityPublicKeySettersV0;

        let stored = IdentityPublicKey::random_key(0, Some(1), PlatformVersion::latest())
            .with_limits(Some(1_000), Some(1_800_000));
        let mut disabled_since = stored.clone();
        disabled_since.set_disabled_at(1_700_000_000);

        assert!(same_key(&stored, &disabled_since));
        assert!(same_key(&disabled_since, &stored));
    }

    /// Whether a key has a budget or an expiry is fixed when it is added: a
    /// limit can be raised but never added or removed. A disagreement on the
    /// presence of a limit is a different key.
    #[test]
    fn same_key_rejects_a_different_limit_shape() {
        let base = IdentityPublicKey::random_key(0, Some(1), PlatformVersion::latest());
        let budget_only = base.clone().with_limits(Some(1_000), None);
        let expiry_only = base.clone().with_limits(None, Some(1_800_000));
        let limits_none = base.clone().with_limits(None, None);

        assert!(!same_key(&budget_only, &expiry_only));
        assert!(
            !same_key(&budget_only, &limits_none),
            "a budget alone tells two keys apart"
        );
        assert!(
            !same_key(&expiry_only, &limits_none),
            "and so does an expiry alone"
        );
        assert!(
            !same_key(&base, &budget_only),
            "a V0 key never gains a budget"
        );
        assert!(!same_key(&expiry_only, &base), "nor an expiry");
    }

    /// `IdentityKeyLimitsUpdate` raises a V1 key's `total_budget` and moves its
    /// `expires_at` without changing the key, so a snapshot taken before the
    /// update still names it, whichever side moved.
    #[test]
    fn same_key_ignores_raised_key_limits() {
        let base = IdentityPublicKey::random_key(0, Some(1), PlatformVersion::latest());
        let limited = base.clone().with_limits(Some(1_000), Some(1_800_000));
        let raised = base.clone().with_limits(Some(5_000), Some(1_800_000));
        let expiring_later = base.clone().with_limits(Some(1_000), Some(2_400_000));

        assert!(
            same_key(&limited, &raised),
            "a raised budget is the same key"
        );
        assert!(same_key(&raised, &limited));
        assert!(
            same_key(&limited, &expiring_later),
            "a moved expiry is the same key"
        );
        assert!(same_key(&expiring_later, &limited));
    }

    /// A limits update only raises existing limits and preserves the key's
    /// version, so a V1 key never matches a V0 snapshot.
    #[test]
    fn same_key_rejects_a_v1_key_against_a_v0_key() {
        let base = IdentityPublicKey::random_key(0, Some(1), PlatformVersion::latest());
        let limited = base.clone().with_limits(Some(1_000), None);

        assert!(!same_key(&base, &limited));
        assert!(!same_key(&limited, &base));
    }

    /// A V1 key's identifying fields still identify it: `read_only` stands for
    /// the seven, here alongside a raised budget.
    #[test]
    fn same_key_rejects_a_v1_disagreement_outside_its_state() {
        let limited = IdentityPublicKey::random_key(0, Some(1), PlatformVersion::latest())
            .with_limits(Some(1_000), None);
        let IdentityPublicKey::V1(mut altered) = limited.clone().with_limits(Some(5_000), None)
        else {
            panic!("a key with limits is a V1 key");
        };
        altered.read_only = !altered.read_only;

        assert!(
            !same_key(&limited, &IdentityPublicKey::V1(altered)),
            "a key differing outside its state is not this key"
        );
    }

    /// Upstream writes a V1 key without limits as V0, so the two encodings of
    /// one key must still compare equal.
    #[test]
    fn same_key_treats_a_limitless_v1_key_as_its_v0_form() {
        let base = IdentityPublicKey::random_key(0, Some(1), PlatformVersion::latest());
        let limits_none = base.clone().with_limits(None, None);

        assert!(same_key(&base, &limits_none));
        assert!(same_key(&limits_none, &base));
    }

    #[test]
    fn same_key_rejects_a_v1_purpose_mismatch_despite_a_raised_budget() {
        let limited = IdentityPublicKey::random_key(0, Some(1), PlatformVersion::latest())
            .with_limits(Some(1_000), None);
        let IdentityPublicKey::V1(mut altered) = limited.clone().with_limits(Some(5_000), None)
        else {
            panic!("a key with limits is a V1 key");
        };
        altered.purpose = if altered.purpose == Purpose::AUTHENTICATION {
            Purpose::VOTING
        } else {
            Purpose::AUTHENTICATION
        };
        let altered = IdentityPublicKey::V1(altered);

        assert!(!same_key(&limited, &altered));
        assert!(!same_key(&altered, &limited));
    }

    #[test]
    fn same_key_rejects_a_v1_data_mismatch_despite_a_raised_budget() {
        let limited = IdentityPublicKey::random_key(0, Some(1), PlatformVersion::latest())
            .with_limits(Some(1_000), None);
        let IdentityPublicKey::V1(mut altered) = limited.clone().with_limits(Some(5_000), None)
        else {
            panic!("a key with limits is a V1 key");
        };
        let mut data = altered.data.to_vec();
        data[0] ^= 1;
        altered.data = data.into();
        let altered = IdentityPublicKey::V1(altered);

        assert!(!same_key(&limited, &altered));
        assert!(!same_key(&altered, &limited));
    }

    /// A storage filing one key under several placements, each with the given
    /// stored data.
    fn filed_under(
        key: &IdentityPublicKey,
        placements: &[(PrivateKeyTarget, PrivateKeyData)],
    ) -> KeyStorage {
        let mut ks = KeyStorage::default();
        for (target, data) in placements {
            ks.insert_at(
                (target.clone(), key.id()),
                (QualifiedIdentityPublicKey::from(key.clone()), data.clone()),
            );
        }
        ks
    }

    fn derivation_path(seed_hash: u8) -> WalletDerivationPath {
        WalletDerivationPath {
            wallet_seed_hash: [seed_hash; 32],
            derivation_path: DerivationPath::from(vec![]),
        }
    }

    /// A vault placeholder probed first must not hide resident material for the
    /// same key under a later placement — a screen that named the placeholder
    /// would show a key it holds as unusable, and would send the vault a label
    /// its bytes were never stored under.
    #[test]
    fn a_resident_placement_wins_over_a_vault_placeholder() {
        let key = IdentityPublicKey::random_key(0, Some(1), PlatformVersion::latest());
        let resident = crate::test_support::keys::secret_bytes();
        let ks = filed_under(
            &key,
            &[
                (MAIN, PrivateKeyData::InVault),
                (VOTER, PrivateKeyData::Clear(resident)),
            ],
        );

        assert_eq!(
            ks.first_live_candidate(&key),
            Some((VOTER, key.id())),
            "the resident placement is the one to name"
        );
        assert!(
            matches!(
                ks.held_private_key_data(&key),
                Some((PrivateKeyData::Clear(bytes), None)) if bytes == resident
            ),
            "the material comes from the placement that was named"
        );
    }

    /// With one placement there is nothing to prefer: it is named whether its
    /// bytes are resident or in the vault, so a vault-backed key stays usable.
    #[test]
    fn a_lone_placement_is_named_whatever_it_holds() {
        let key = IdentityPublicKey::random_key(0, Some(1), PlatformVersion::latest());

        for data in [
            PrivateKeyData::InVault,
            PrivateKeyData::Clear(crate::test_support::keys::secret_bytes()),
        ] {
            let ks = filed_under(&key, &[(MAIN, data.clone())]);
            assert_eq!(
                ks.first_live_candidate(&key),
                Some((MAIN, key.id())),
                "a lone {data:?} placement is still the answer"
            );
        }
    }

    /// A key nothing is filed for has no placement to name and no material.
    #[test]
    fn an_unheld_key_has_no_placement_and_no_material() {
        let key = IdentityPublicKey::random_key(0, Some(1), PlatformVersion::latest());
        let ks = KeyStorage::default();

        assert_eq!(ks.first_live_candidate(&key), None);
        assert!(ks.held_private_key_data(&key).is_none());
    }

    /// `wallet_derived_at` asks a typed question, not a liveness one: a key
    /// whose first placement carries its own plaintext still finds the wallet
    /// it is derived from under a later placement.
    #[test]
    fn wallet_derived_at_looks_past_a_placement_that_is_not_derived() {
        let key = IdentityPublicKey::random_key(0, Some(1), PlatformVersion::latest());
        let ks = filed_under(
            &key,
            &[
                (
                    MAIN,
                    PrivateKeyData::Clear(crate::test_support::keys::secret_bytes()),
                ),
                (
                    VOTER,
                    PrivateKeyData::AtWalletDerivationPath(derivation_path(0x66)),
                ),
            ],
        );

        assert_eq!(
            ks.wallet_derived_at(&key).map(|path| path.wallet_seed_hash),
            Some([0x66; 32]),
            "the wallet is found under the placement that names it"
        );

        let plaintext_only = filed_under(
            &key,
            &[(
                MAIN,
                PrivateKeyData::Clear(crate::test_support::keys::secret_bytes()),
            )],
        );
        assert!(
            plaintext_only.wallet_derived_at(&key).is_none(),
            "a key no placement derives has no wallet"
        );
    }

    /// `is_in_vault` and `public_key_for` probes: a vault placeholder reports
    /// `true` and still surfaces its public key; a plaintext key reports
    /// `false`.
    #[test]
    fn in_vault_and_public_key_probes() {
        let mut ks = storage_with_plaintext_and_derived(
            crate::test_support::keys::secret_bytes(),
            crate::test_support::keys::secret_bytes(),
        );
        let keys: Vec<_> = ks.private_keys.keys().cloned().collect();
        ks.take_plaintext_for_vault();
        // The two plaintext keys are now InVault; the derived one is not.
        let mut in_vault_count = 0;
        for k in &keys {
            assert!(
                ks.public_key_for(k).is_some(),
                "public key always available"
            );
            if ks.is_in_vault(k) {
                in_vault_count += 1;
            }
        }
        assert_eq!(in_vault_count, 2);
    }

    /// SEC-102: a wallet-only rebuild must not drop a stored key it did not
    /// recreate, nor replace a held private half with a derivation path.
    #[test]
    fn a_wallet_rebuild_keeps_every_stored_key_it_did_not_recreate() {
        let pv = PlatformVersion::latest();
        let pasted = IdentityPublicKey::random_key(9, Some(9), pv);
        let pasted_secret = crate::test_support::keys::secret_bytes();
        let sealed = IdentityPublicKey::random_key(4, Some(4), pv);
        let derived = IdentityPublicKey::random_key(0, Some(10), pv);
        let fresh_wallet_key = IdentityPublicKey::random_key(5, Some(5), pv);
        let entry = |key: &IdentityPublicKey, data: PrivateKeyData| {
            (QualifiedIdentityPublicKey::from(key.clone()), data)
        };

        let mut stored = KeyStorage::default();
        stored.insert_at(
            (MAIN, 9),
            entry(&pasted, PrivateKeyData::Clear(pasted_secret)),
        );
        // Held in the vault AND derivable from the wallet: the vault copy wins.
        stored.insert_at((MAIN, 4), entry(&sealed, PrivateKeyData::InVault));
        stored.insert_at(
            (MAIN, 0),
            entry(
                &derived,
                PrivateKeyData::AtWalletDerivationPath(derivation_path(0x01)),
            ),
        );

        let mut rebuilt = KeyStorage::default();
        rebuilt.insert_at(
            (MAIN, 4),
            entry(
                &sealed,
                PrivateKeyData::AtWalletDerivationPath(derivation_path(0x02)),
            ),
        );
        rebuilt.insert_at(
            (MAIN, 0),
            entry(
                &derived,
                PrivateKeyData::AtWalletDerivationPath(derivation_path(0x02)),
            ),
        );
        rebuilt.insert_at(
            (MAIN, 5),
            entry(
                &fresh_wallet_key,
                PrivateKeyData::AtWalletDerivationPath(derivation_path(0x02)),
            ),
        );

        rebuilt.retain_local_keys_from(stored);

        assert_eq!(
            rebuilt.keys_set(),
            [(MAIN, 0), (MAIN, 4), (MAIN, 5), (MAIN, 9)].into(),
            "every stored and every rediscovered key survives"
        );
        assert!(
            matches!(
                rebuilt.entry_at(&(MAIN, 9)),
                Some((_, PrivateKeyData::Clear(bytes))) if *bytes == pasted_secret
            ),
            "a pasted key the wallet cannot derive is kept"
        );
        assert!(
            rebuilt.is_in_vault(&(MAIN, 4)),
            "a vault-held key is not downgraded to a derivation path"
        );
        assert!(
            matches!(
                rebuilt.entry_at(&(MAIN, 0)),
                Some((_, PrivateKeyData::AtWalletDerivationPath(path)))
                    if path.wallet_seed_hash == [0x02; 32]
            ),
            "a stored derivation path is refreshed by the rebuild"
        );
    }

    /// A key imported before its wallet was loaded carries no wallet path; the
    /// rebuild that finds it in the wallet supplies one, and the merge keeps
    /// it alongside the held private half, or the identity loses its wallet.
    #[test]
    fn a_held_key_takes_the_wallet_path_the_rebuild_discovered() {
        let pv = PlatformVersion::latest();
        let imported = IdentityPublicKey::random_key(4, Some(4), pv);
        let mut stored = KeyStorage::default();
        stored.insert_at(
            (MAIN, 4),
            (
                QualifiedIdentityPublicKey::from(imported.clone()),
                PrivateKeyData::InVault,
            ),
        );
        let mut rebuilt = KeyStorage::default();
        rebuilt.insert_at(
            (MAIN, 4),
            (
                QualifiedIdentityPublicKey::from_identity_public_key_in_wallet(
                    imported,
                    Some(derivation_path(0x02)),
                ),
                PrivateKeyData::AtWalletDerivationPath(derivation_path(0x02)),
            ),
        );

        rebuilt.retain_local_keys_from(stored);

        assert!(
            rebuilt.is_in_vault(&(MAIN, 4)),
            "the held private half is kept"
        );
        assert_eq!(
            rebuilt
                .entry_at(&(MAIN, 4))
                .and_then(|(key, _)| key.in_wallet_at_derivation_path.as_ref())
                .map(|path| path.wallet_seed_hash),
            Some([0x02; 32]),
            "the wallet path the rebuild discovered is kept"
        );
    }

    /// SEC-002: a stale stored entry held in the vault never displaces the
    /// on-chain key at its id: the rebuild takes the slot, so the identity
    /// keeps signing with the key the wallet derives. The vault keeps the
    /// secret.
    #[test]
    fn a_stale_vaulted_secret_never_displaces_the_on_chain_key() {
        let pv = PlatformVersion::latest();
        let stale = IdentityPublicKey::random_key(7, Some(71), pv);
        let on_chain = IdentityPublicKey::random_key(7, Some(72), pv);
        assert!(!same_key(&stale, &on_chain), "fixture: two different keys");
        let stored = filed_under(&stale, &[(MAIN, PrivateKeyData::InVault)]);
        let mut rebuilt = filed_under(
            &on_chain,
            &[(
                MAIN,
                PrivateKeyData::AtWalletDerivationPath(derivation_path(0x02)),
            )],
        );

        rebuilt.retain_local_keys_from(stored);

        assert!(
            matches!(
                rebuilt.entry_at(&(MAIN, 7)),
                Some((public_key, PrivateKeyData::AtWalletDerivationPath(path)))
                    if path.wallet_seed_hash == [0x02; 32]
                        && same_key(&public_key.identity_public_key, &on_chain)
            ),
            "the on-chain key must stay filed at its id"
        );
        assert!(
            rebuilt.candidates(&on_chain).next().is_some(),
            "the on-chain key must remain usable for signing"
        );
    }

    /// A stale stored secret whose only copy is in the blob is never
    /// destroyed: it keeps the slot, bytes intact, until a save moves it into
    /// the vault.
    #[test]
    fn a_stale_secret_held_only_in_the_blob_is_kept() {
        let pv = PlatformVersion::latest();
        let stale = IdentityPublicKey::random_key(7, Some(71), pv);
        let on_chain = IdentityPublicKey::random_key(7, Some(72), pv);
        for data in [
            PrivateKeyData::Clear(crate::test_support::keys::secret_bytes()),
            PrivateKeyData::AlwaysClear(crate::test_support::keys::secret_bytes()),
            PrivateKeyData::Encrypted(vec![0x79; 48]),
        ] {
            let stored = filed_under(&stale, &[(MAIN, data.clone())]);
            let mut rebuilt = filed_under(
                &on_chain,
                &[(
                    MAIN,
                    PrivateKeyData::AtWalletDerivationPath(derivation_path(0x02)),
                )],
            );

            rebuilt.retain_local_keys_from(stored);

            assert!(
                matches!(
                    rebuilt.entry_at(&(MAIN, 7)),
                    Some((public_key, kept))
                        if *kept == data && same_key(&public_key.identity_public_key, &stale)
                ),
                "the only copy of a stale secret must survive the rebuild: {data:?}"
            );
        }
    }

    /// A held stored secret for the same key keeps its private half but takes
    /// the rebuild's public key, so a key disabled on-chain since the save is
    /// not offered as still usable.
    #[test]
    fn a_held_stored_secret_takes_the_rebuilds_disabled_at() {
        use dash_sdk::dpp::identity::identity_public_key::accessors::v0::{
            IdentityPublicKeyGettersV0, IdentityPublicKeySettersV0,
        };

        let pv = PlatformVersion::latest();
        let saved = IdentityPublicKey::random_key(3, Some(31), pv);
        let mut disabled_on_chain = saved.clone();
        disabled_on_chain.set_disabled_at(1_700_000_000);
        let stored = filed_under(&saved, &[(MAIN, PrivateKeyData::InVault)]);
        let mut rebuilt = filed_under(
            &disabled_on_chain,
            &[(
                MAIN,
                PrivateKeyData::AtWalletDerivationPath(derivation_path(0x02)),
            )],
        );

        rebuilt.retain_local_keys_from(stored);

        let (public_key, data) = rebuilt.entry_at(&(MAIN, 3)).expect("key kept");
        assert!(
            matches!(data, PrivateKeyData::InVault),
            "the held private half survives"
        );
        assert_eq!(
            public_key.identity_public_key.disabled_at(),
            Some(1_700_000_000),
            "the on-chain disabled_at replaces the stale snapshot"
        );
    }

    /// Re-entering a key's private half after its limits were raised fills
    /// the slot its earlier snapshot holds, with the raised public half.
    #[test]
    fn a_private_key_entered_after_a_limits_raise_fills_the_keys_own_slot() {
        let base = IdentityPublicKey::random_key(3, Some(31), PlatformVersion::latest());
        let saved = base.clone().with_limits(Some(1_000), Some(1_800_000));
        let raised = base.with_limits(Some(5_000), Some(2_400_000));
        let mut ks = filed_under(
            &saved,
            &[(
                MAIN,
                PrivateKeyData::AtWalletDerivationPath(derivation_path(0x01)),
            )],
        );
        let secret = crate::test_support::keys::secret_bytes();

        ks.insert_non_encrypted(
            (MAIN, 3),
            (QualifiedIdentityPublicKey::from(raised.clone()), secret),
        )
        .expect("a raised limit does not make the slot another key's");

        let (public_key, data) = ks.entry_at(&(MAIN, 3)).expect("key filed");
        assert!(matches!(data, PrivateKeyData::Clear(bytes) if *bytes == secret));
        assert_eq!(public_key.identity_public_key, raised);
    }

    /// A wallet rescan finding a key whose limits were raised since its held
    /// private half was saved leaves that entry as it is.
    #[test]
    fn a_wallet_derived_key_after_a_limits_raise_keeps_the_held_entry() {
        let base = IdentityPublicKey::random_key(3, Some(31), PlatformVersion::latest());
        let saved = base.clone().with_limits(Some(1_000), Some(1_800_000));
        let raised = base.with_limits(Some(5_000), Some(2_400_000));
        let mut ks = filed_under(&saved, &[(MAIN, PrivateKeyData::InVault)]);

        ks.insert_wallet_derived(
            (MAIN, 3),
            QualifiedIdentityPublicKey::from(raised),
            derivation_path(0x01),
        )
        .expect("a raised limit does not make the slot another key's");

        let (public_key, data) = ks.entry_at(&(MAIN, 3)).expect("key kept");
        assert!(matches!(data, PrivateKeyData::InVault));
        assert_eq!(public_key.identity_public_key, saved);
    }

    /// A held stored secret whose key's limits were raised since the save
    /// keeps its private half and takes the rebuild's raised limits.
    #[test]
    fn a_held_stored_secret_takes_the_rebuilds_raised_limits() {
        use dash_sdk::dpp::identity::identity_public_key::accessors::v1::IdentityPublicKeyGettersV1;

        let pv = PlatformVersion::latest();
        let base = IdentityPublicKey::random_key(3, Some(31), pv);
        let saved = base.clone().with_limits(Some(1_000), Some(1_800_000));
        let raised = base.with_limits(Some(5_000), Some(2_400_000));
        let stored = filed_under(&saved, &[(MAIN, PrivateKeyData::InVault)]);
        let mut rebuilt = filed_under(
            &raised,
            &[(
                MAIN,
                PrivateKeyData::AtWalletDerivationPath(derivation_path(0x02)),
            )],
        );

        rebuilt.retain_local_keys_from(stored);

        let (public_key, data) = rebuilt.entry_at(&(MAIN, 3)).expect("key kept");
        assert!(
            matches!(data, PrivateKeyData::InVault),
            "the held private half survives"
        );
        assert_eq!(public_key.identity_public_key, raised);
        assert_eq!(public_key.identity_public_key.total_budget(), Some(5_000));
    }

    /// A stored derivation path never displaces a private half the rebuild
    /// itself holds.
    #[test]
    fn a_stored_derivation_path_does_not_displace_a_rebuilt_private_key() {
        let pv = PlatformVersion::latest();
        let key = IdentityPublicKey::random_key(2, Some(2), pv);
        let stored = filed_under(
            &key,
            &[(
                MAIN,
                PrivateKeyData::AtWalletDerivationPath(derivation_path(0x01)),
            )],
        );
        let mut rebuilt = filed_under(&key, &[(MAIN, PrivateKeyData::InVault)]);

        rebuilt.retain_local_keys_from(stored);

        assert!(rebuilt.is_in_vault(&(MAIN, 2)));
    }
}
