pub mod encrypted_key_storage;
pub mod identity_meta;
pub mod key_placement;
pub mod qualified_identity_public_key;

// TODO(det): this upward edge is fixed by the `SecretAccess::with_secret`
// contract, whose closures must return `Result<_, TaskError>`. Removing it
// requires making that secret-seam chokepoint generic over the closure error
// type — a wallet_backend change out of scope here.
use crate::backend_task::error::{SigningKeyUnavailableCause, TaskError};
use crate::model::dpns_usernames::{
    DPNS_SIGNING_KEY_TYPES, dpns_security_levels, dpns_signing_requirement,
};
use crate::model::identity_key_usability::{
    KeyLookupOnly, KeyRequirements, PLATFORM_SIGNING_KEY_TYPES, SigningScope,
    document_security_levels, now_ms,
};
use crate::model::qualified_identity::encrypted_key_storage::{
    KeyStorage, ResolvedPrivateKey, same_key,
};
use crate::model::qualified_identity::key_placement::KeyPlacement;
use crate::model::qualified_identity::qualified_identity_public_key::QualifiedIdentityPublicKey;
use crate::model::user_role::UserRole;
use crate::model::wallet::{Wallet, WalletSeedHash};
use bincode::{Decode, Encode};
use dash_sdk::dashcore_rpc::dashcore::{PubkeyHash, signer};
use dash_sdk::dpp::async_trait::async_trait;
use dash_sdk::dpp::dashcore::address::Payload;
use dash_sdk::dpp::dashcore::{Address, Network, ScriptHash};
use dash_sdk::dpp::data_contract::DataContract;
use dash_sdk::dpp::data_contract::accessors::v0::DataContractV0Getters;
use dash_sdk::dpp::data_contract::document_type::DocumentTypeRef;
use dash_sdk::dpp::ed25519_dalek::Signer as EDDSASigner;
use dash_sdk::dpp::identity::KeyType::{BIP13_SCRIPT_HASH, ECDSA_HASH160};
use dash_sdk::dpp::identity::accessors::IdentityGettersV0;
use dash_sdk::dpp::identity::hash::IdentityPublicKeyHashMethodsV0;
use dash_sdk::dpp::identity::identity_public_key::accessors::v0::IdentityPublicKeyGettersV0;
use dash_sdk::dpp::identity::signer::Signer;
use dash_sdk::dpp::identity::{Identity, KeyID, KeyType, Purpose, SecurityLevel, TimestampMillis};
use dash_sdk::dpp::key_wallet::bip32::ChildNumber;
use dash_sdk::dpp::platform_value::BinaryData;
use dash_sdk::dpp::platform_value::string_encoding::Encoding;
use dash_sdk::dpp::state_transition::errors::InvalidIdentityPublicKeyTypeError;
use dash_sdk::dpp::{ProtocolError, bls, ed25519_dalek};
use dash_sdk::platform::IdentityPublicKey;
use std::collections::BTreeMap;
use std::fmt::{Display, Formatter};
use std::sync::{Arc, RwLock};
use zeroize::Zeroizing;

#[derive(Debug, Encode, Decode, PartialEq, Clone, Copy)]
pub enum IdentityType {
    User,
    Masternode,
    Evonode,
}

impl IdentityType {
    pub fn default_encoding(&self) -> Encoding {
        match self {
            IdentityType::User => Encoding::Base58,
            IdentityType::Masternode => Encoding::Hex,
            IdentityType::Evonode => Encoding::Hex,
        }
    }

    /// Stable persistence tag, decoupled from the derived `Debug`
    /// representation. Stored blobs and their filters share this mapping, so a
    /// variant rename can never silently change a discriminator on disk.
    pub const fn as_tag(&self) -> &'static str {
        match self {
            IdentityType::User => "User",
            IdentityType::Masternode => "Masternode",
            IdentityType::Evonode => "Evonode",
        }
    }

    /// Inverse of [`IdentityType::as_tag`]. Returns `None` for an unknown tag.
    pub fn from_tag(tag: &str) -> Option<Self> {
        match tag {
            "User" => Some(IdentityType::User),
            "Masternode" => Some(IdentityType::Masternode),
            "Evonode" => Some(IdentityType::Evonode),
            _ => None,
        }
    }
}

impl Display for IdentityType {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            IdentityType::User => write!(f, "User"),
            IdentityType::Masternode => write!(f, "Masternode"),
            IdentityType::Evonode => write!(f, "Evonode"),
        }
    }
}

/// Presence of the three masternode/evonode key roles on a loaded node.
///
/// A node loads read-only without any keys; each role can be present or absent
/// independently. Used by the Masternodes card grid to render the compact
/// `V O P` key-status indicator (present roles emphasised, absent roles dimmed)
/// — never colour-only (NFR-6).
///
/// Role → purpose mapping (see `verify_*_key_exists_on_identity` in
/// `backend_task/identity/mod.rs`):
/// * Voting  → a `PrivateKeyOnVoterIdentity` key / `associated_voter_identity`
/// * Owner   → a main-identity key with [`Purpose::OWNER`]
/// * Payout  → a main-identity key with [`Purpose::TRANSFER`]
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct MasternodeKeyPresence {
    pub voting: bool,
    pub owner: bool,
    pub payout: bool,
}

/// An `OWNER`-key withdrawal was asked to pay an address other than the
/// identity's registered payout address, which Platform does not permit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OwnerKeyWithdrawalNotAllowed;

/// No key could be resolved to sign an identity credit withdrawal: the
/// explicitly requested key is unknown, disabled, or not one this app can sign
/// with, or — when no key was requested — the identity holds no active,
/// locally-signable `TRANSFER`/`OWNER` key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NoUsableWithdrawalKey;

/// No key could be resolved to sign an identity credit transfer: the explicitly
/// requested key is unknown, disabled, or not one this app can sign with, or —
/// when no key was requested — the identity holds no active, locally-signable
/// `TRANSFER` key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NoUsableTransferKey;

/// Which of an identity's key stores a private half is filed under.
///
/// Deliberately has no conversion from [`Purpose`]: a key's purpose does not
/// determine its store, since a voting-purpose key filed on the main identity is
/// a supported shape. Ask
/// [`KeyStorage::candidates`](encrypted_key_storage::KeyStorage::candidates)
/// where a private half is, or [`QualifiedIdentity::placement_of`] where a new
/// one belongs.
#[derive(Debug, Encode, Decode, Clone, Hash, Ord, PartialOrd, Eq, PartialEq)]
#[allow(clippy::enum_variant_names)]
pub enum PrivateKeyTarget {
    PrivateKeyOnMainIdentity,
    PrivateKeyOnVoterIdentity,
    PrivateKeyOnOperatorIdentity,
}

#[derive(Debug, Encode, Decode, Clone, PartialEq)]
pub struct DPNSNameInfo {
    pub name: String,
    pub acquired_at: u64,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum IdentityStatus {
    /// Identity status is unknown, refresh is required.
    #[default]
    Unknown = 0,
    /// Identity creation is in progress, but not yet completed. It can be also an error condition.
    PendingCreation = 1,
    /// Identity is in a normal state, fully functional.
    Active = 2,
    /// Identity not found on the platform, either failed creation or invalid.
    NotFound = 3,
    /// Identity creation failed, it can be due to various reasons.
    FailedCreation = 4,
}
impl From<u8> for IdentityStatus {
    fn from(value: u8) -> Self {
        match value {
            0 => IdentityStatus::Unknown,
            1 => IdentityStatus::PendingCreation,
            2 => IdentityStatus::Active,
            3 => IdentityStatus::NotFound,
            4 => IdentityStatus::FailedCreation,
            _ => IdentityStatus::Unknown, // Default to Unknown for any other value
        }
    }
}

impl From<IdentityStatus> for u8 {
    fn from(status: IdentityStatus) -> Self {
        match status {
            IdentityStatus::Unknown => 0,
            IdentityStatus::PendingCreation => 1,
            IdentityStatus::Active => 2,
            IdentityStatus::NotFound => 3,
            IdentityStatus::FailedCreation => 4,
        }
    }
}

impl Display for IdentityStatus {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            IdentityStatus::Unknown => write!(f, "Unknown"),
            IdentityStatus::PendingCreation => write!(f, "Pending Creation"),
            IdentityStatus::Active => write!(f, "Active"),
            IdentityStatus::NotFound => write!(f, "Not Found"),
            IdentityStatus::FailedCreation => write!(f, "Creation Failed"),
        }
    }
}

impl IdentityStatus {
    /// Returns identity status as a u8 value, for serialization
    pub fn as_u8(&self) -> u8 {
        (*self).into()
    }
    /// Constructs identity status from an u8 value, for deserialization
    pub fn from_u8(x: u8) -> Self {
        Self::from(x)
    }

    /// Returns true if the identity status can be updated to the `to` status.
    pub fn can_update(&self, to: &Self) -> bool {
        use IdentityStatus::*;
        let from = self;
        if from == to {
            return true; // No change needed
        }

        match (from, to) {
            // PendingCreation can be updated to FailedCreation or Active
            (PendingCreation, FailedCreation) => true,
            (PendingCreation, Active) => true,

            // FailedCreation can be updated to Active (but it's unlikely)
            (FailedCreation, Active) => true,

            // Active might disappear - update to NotFound
            (Active, NotFound) => true,

            // Unknown can be updated to Active or NotFound
            (Unknown, Active) => true,
            (Unknown, NotFound) => true,

            // NotFound can be updated to Active or Unknown
            (NotFound, Active) => true,

            _ => false,
        }
    }

    /// Update identity status to the `to` status if the update is allowed.
    ///
    /// See [`IdentityStatus::can_update`] for the rules of updating.
    pub fn update(&mut self, to: Self) {
        if self.can_update(&to) {
            *self = to;
        } else {
            tracing::trace!(
                "Invalid attempt to  update identity status from {:?} to {:?}",
                self,
                to
            );
        }
    }
}

#[derive(Debug, Clone)]
pub struct QualifiedIdentity {
    pub identity: Identity,
    pub associated_voter_identity: Option<(Identity, IdentityPublicKey)>,
    pub associated_operator_identity: Option<(Identity, IdentityPublicKey)>,
    pub associated_owner_key_id: Option<KeyID>,
    pub identity_type: IdentityType,
    /// Administrative node name; the encoded slot is retained for identity storage compatibility.
    pub alias: Option<String>,
    pub private_keys: KeyStorage,
    pub dpns_names: Vec<DPNSNameInfo>,
    pub associated_wallets: BTreeMap<WalletSeedHash, Arc<RwLock<Wallet>>>,
    /// The JIT secret chokepoint, attached alongside `associated_wallets` when
    /// the identity is hydrated. Lets the async `sign` path fetch the HD seed
    /// just-in-time (no parked seed read) for the ECDSA_HASH160 recovery scan.
    /// Skipped by Encode/Decode and excluded from `PartialEq`, exactly like
    /// `associated_wallets` — it is a runtime wiring handle, not identity data.
    pub secret_access: Option<crate::wallet_backend::SecretAccess>,
    /// The index used to register the identity
    pub wallet_index: Option<u32>,
    pub top_ups: BTreeMap<u32, u64>,
    pub status: IdentityStatus,
    pub network: Network,
}

impl AsRef<QualifiedIdentity> for QualifiedIdentity {
    fn as_ref(&self) -> &QualifiedIdentity {
        self
    }
}

impl PartialEq for QualifiedIdentity {
    fn eq(&self, other: &Self) -> bool {
        self.identity == other.identity
            && self.associated_voter_identity == other.associated_voter_identity
            && self.associated_operator_identity == other.associated_operator_identity
            && self.associated_owner_key_id == other.associated_owner_key_id
            && self.identity_type == other.identity_type
            && self.wallet_index == other.wallet_index
            && self.alias == other.alias
            && self.private_keys == other.private_keys
            && self.dpns_names == other.dpns_names
        // `associated_wallets` is ignored in this comparison
    }
}

// Implement Encode manually for QualifiedIdentity, excluding decrypted_wallets
impl Encode for QualifiedIdentity {
    fn encode<E: bincode::enc::Encoder>(
        &self,
        encoder: &mut E,
    ) -> Result<(), bincode::error::EncodeError> {
        self.identity.encode(encoder)?;
        self.associated_voter_identity.encode(encoder)?;
        self.associated_operator_identity.encode(encoder)?;
        self.associated_owner_key_id.encode(encoder)?;
        self.identity_type.encode(encoder)?;
        self.alias.encode(encoder)?;
        self.private_keys.encode(encoder)?;
        self.dpns_names.encode(encoder)?;
        // `decrypted_wallets` is skipped

        // we don't encode/decode status - it's stored in the database
        // self.status.encode(encoder)?;
        Ok(())
    }
}

// Implement Decode manually for QualifiedIdentity, excluding decrypted_wallets
impl<C> Decode<C> for QualifiedIdentity {
    fn decode<D: bincode::de::Decoder<Context = C>>(
        decoder: &mut D,
    ) -> Result<Self, bincode::error::DecodeError> {
        Ok(Self {
            identity: Identity::decode(decoder)?,
            associated_voter_identity: Option::<(Identity, IdentityPublicKey)>::decode(decoder)?,
            associated_operator_identity: Option::<(Identity, IdentityPublicKey)>::decode(decoder)?,
            associated_owner_key_id: Option::<KeyID>::decode(decoder)?,
            identity_type: IdentityType::decode(decoder)?,
            alias: Option::<String>::decode(decoder)?,
            private_keys: KeyStorage::decode(decoder)?,
            dpns_names: Vec::<DPNSNameInfo>::decode(decoder)?,
            associated_wallets: BTreeMap::new(), // Initialize with an empty vector
            secret_access: None,                 // Runtime wiring, attached at hydration
            wallet_index: None,
            top_ups: Default::default(),
            status: IdentityStatus::Unknown, // Loaded from the database, not encoded
            network: Network::Mainnet,       // Loaded from the database, not encoded
        })
    }
}

/// The sentence naming the wallet a signing key comes from.
///
/// Named wallets are listed by alias. A wallet that is on this device but has no
/// name is described as such, so the user is not told to re-import a wallet they
/// still have. Only when no associated wallet is loaded does the sentence say the
/// wallet is missing.
fn signing_wallet_sentence(names: &[String], unnamed_on_device: bool) -> String {
    if !names.is_empty() {
        format!(
            "The key comes from the wallet {wallet_names}.",
            wallet_names = names.join(", ")
        )
    } else if unnamed_on_device {
        "The key comes from an unnamed wallet on this device.".to_string()
    } else {
        "The key comes from a wallet that is not on this device.".to_string()
    }
}

/// A plain-language name for a key purpose, for user-facing messages.
fn purpose_label(purpose: Purpose) -> &'static str {
    match purpose {
        Purpose::AUTHENTICATION => "authentication",
        Purpose::ENCRYPTION => "encryption",
        Purpose::DECRYPTION => "decryption",
        Purpose::TRANSFER => "transfer",
        Purpose::SYSTEM => "system",
        Purpose::VOTING => "voting",
        Purpose::OWNER => "owner",
    }
}

impl Display for QualifiedIdentity {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.display_string())
    }
}

/// `QualifiedIdentity` as the signer upstream's key selector sees: it admits
/// only keys whose private half this device can obtain
/// ([`QualifiedIdentity::holds_obtainable_key`]). The identity's own
/// [`Signer::can_sign_with`] is a cheaper per-frame check that also accepts a
/// key filed under a wallet that is not on this device, or in the legacy
/// encrypted form; selecting such a key would fail at signing time.
///
/// For key selection only: hand the identity itself to anything that signs.
/// `sign` and `sign_create_witness` forward to the identity without
/// re-checking [`QualifiedIdentity::holds_obtainable_key`], so a key this
/// device cannot obtain still fails with the identity's own typed signing
/// errors (e.g. a missing wallet seed) rather than a generic refusal.
struct ObtainableKeys<'a>(&'a QualifiedIdentity);

/// Names only the identity: the view carries no state of its own.
impl std::fmt::Debug for ObtainableKeys<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("ObtainableKeys")
            .field(&self.0.identity.id())
            .finish()
    }
}

#[async_trait]
impl Signer<IdentityPublicKey> for ObtainableKeys<'_> {
    async fn sign(
        &self,
        key: &IdentityPublicKey,
        data: &[u8],
    ) -> Result<BinaryData, ProtocolError> {
        self.0.sign(key, data).await
    }

    async fn sign_create_witness(
        &self,
        key: &IdentityPublicKey,
        data: &[u8],
    ) -> Result<dash_sdk::dpp::address_funds::AddressWitness, ProtocolError> {
        self.0.sign_create_witness(key, data).await
    }

    fn can_sign_with(&self, key: &IdentityPublicKey) -> bool {
        self.0.holds_obtainable_key(key)
    }
}

#[async_trait]
impl Signer<IdentityPublicKey> for QualifiedIdentity {
    async fn sign(
        &self,
        identity_public_key: &IdentityPublicKey,
        data: &[u8],
    ) -> Result<BinaryData, ProtocolError> {
        let key_id = identity_public_key.id();

        tracing::debug!(
            identity_id = %self.identity.id().to_string(Encoding::Base58),
            key_id = key_id,
            key_purpose = ?identity_public_key.purpose(),
            key_type = ?identity_public_key.key_type(),
            "Attempting to sign with key"
        );

        // Resolve the signing key wherever its private half is filed, without
        // ever reading a wallet's parked seed (see
        // [`Self::resolve_private_key_bytes`]).
        let resolved = self
            .resolve_private_key_bytes(identity_public_key)
            .await
            .map_err(|e| self.signing_key_unavailable(identity_public_key, &e))?;

        let (_, private_key) = resolved.ok_or_else(|| {
            tracing::error!(
                key_id = key_id,
                purpose = ?identity_public_key.purpose(),
                "Key not found in identity"
            );
            // Only dump the identity's available keys when resolution failed —
            // this is the diagnostic that actually matters, off the hot path.
            for ((t, id), (pub_key, _)) in self.private_keys.iter() {
                tracing::debug!(
                    target = ?t,
                    key_id = id,
                    purpose = ?pub_key.identity_public_key.purpose(),
                    key_type = ?pub_key.identity_public_key.key_type(),
                    "Available key in identity"
                );
            }
            // Marked so the caller reports a missing key, not a network failure.
            self.signing_key_unavailable(identity_public_key, &TaskError::IdentityKeyMissing)
        })?;

        tracing::debug!("Successfully resolved private key, proceeding to sign");
        match identity_public_key.key_type() {
            KeyType::ECDSA_SECP256K1 | KeyType::ECDSA_HASH160 => {
                // For ECDSA_HASH160, verify that the private key matches the public key hash on Platform
                // If there's a mismatch (due to incorrect stored derivation path), regenerate the correct path
                if identity_public_key.key_type() == KeyType::ECDSA_HASH160 {
                    use dash_sdk::dpp::dashcore::PublicKey;
                    use dash_sdk::dpp::dashcore::ecdsa::EcdsaSecretKey;
                    use dash_sdk::dpp::dashcore::hashes::{ripemd160, sha256};

                    let platform_key_data = identity_public_key.data().as_slice();

                    if let Ok(secret_key) = EcdsaSecretKey::from_bytes(&private_key) {
                        let derived_pubkey = PublicKey::new(secret_key.public_key());
                        let pubkey_bytes = derived_pubkey.to_bytes();
                        let sha256_hash = sha256::Hash::hash(&pubkey_bytes);
                        let hash160 = ripemd160::Hash::hash(sha256_hash.as_byte_array());

                        if hash160.as_byte_array() != platform_key_data {
                            // Mismatch detected — scan identity indices to find
                            // the correct derivation path. The HD seed is
                            // fetched just-in-time through the JIT chokepoint
                            // (no parked-seed read) and the scan runs inside the
                            // closure, so the seed never enters this layer.
                            if let Some(found) = self
                                .sign_via_hash160_path_scan(data, key_id, platform_key_data)
                                .await?
                            {
                                return Ok(found);
                            }

                            tracing::error!(
                                derived = %hex::encode(hash160.as_byte_array()),
                                platform = %hex::encode(platform_key_data),
                                "Key mismatch and could not find correct derivation path after scanning"
                            );
                        }
                    }
                }

                let signature = signer::sign(data, &private_key[..])?;
                Ok(signature.to_vec().into())
            }
            KeyType::BLS12_381 => {
                let pk = bls::SecretKey::from_be_bytes(&private_key).ok_or(
                    ProtocolError::Generic("bls private key from bytes isn't correct".to_string()),
                )?;
                Ok(pk.sign(data)?.to_bytes().to_vec().into())
            }
            KeyType::EDDSA_25519_HASH160 => {
                let pk = ed25519_dalek::SigningKey::from(&*private_key);
                Ok(pk.sign(data).to_vec().into())
            }
            // the default behavior from
            // https://github.com/dashevo/platform/blob/6b02b26e5cd3a7c877c5fdfe40c4a4385a8dda15/packages/js-dpp/lib/stateTransition/AbstractStateTransition.js#L187
            // is to return the error for the BIP13_SCRIPT_HASH
            KeyType::BIP13_SCRIPT_HASH => Err(ProtocolError::InvalidIdentityPublicKeyTypeError(
                InvalidIdentityPublicKeyTypeError::new(identity_public_key.key_type()),
            )),
        }
    }

    /// Whether a private half for `identity_public_key` is filed anywhere on
    /// this identity.
    ///
    /// Synchronous, so it cannot reach the vault: it answers from the stored
    /// placements alone. A key whose only placement is a vault placeholder whose
    /// secret has gone therefore reads as signable here while
    /// [`QualifiedIdentity::resolve_private_key_bytes`] — which actually fetches
    /// bytes — reports it unusable. That asymmetry is deliberate: this is a
    /// cheap per-frame predicate for enabling UI, and the resolver is the
    /// authority.
    fn can_sign_with(&self, identity_public_key: &IdentityPublicKey) -> bool {
        self.private_keys
            .candidates(identity_public_key)
            .next()
            .is_some()
    }

    async fn sign_create_witness(
        &self,
        identity_public_key: &IdentityPublicKey,
        data: &[u8],
    ) -> Result<dash_sdk::dpp::address_funds::AddressWitness, ProtocolError> {
        use dash_sdk::dpp::address_funds::AddressWitness;

        // First, sign the data to get the signature (compact recoverable signature)
        // The public key will be recovered from the signature during verification
        let signature = self.sign(identity_public_key, data).await?;

        // Create the appropriate AddressWitness based on the key type
        match identity_public_key.key_type() {
            KeyType::ECDSA_SECP256K1 | KeyType::ECDSA_HASH160 => {
                // P2PKH witness only needs the recoverable signature
                Ok(AddressWitness::P2pkh { signature })
            }
            KeyType::EDDSA_25519_HASH160 => {
                // Ed25519 keys are not supported for address witnesses (P2PKH requires ECDSA)
                Err(ProtocolError::InvalidIdentityPublicKeyTypeError(
                    InvalidIdentityPublicKeyTypeError::new(identity_public_key.key_type()),
                ))
            }
            KeyType::BIP13_SCRIPT_HASH => {
                // For script hash, we would need the redeem script which isn't available from just the key
                Err(ProtocolError::InvalidIdentityPublicKeyTypeError(
                    InvalidIdentityPublicKeyTypeError::new(identity_public_key.key_type()),
                ))
            }
            KeyType::BLS12_381 => {
                // BLS keys are not supported for address witnesses
                Err(ProtocolError::InvalidIdentityPublicKeyTypeError(
                    InvalidIdentityPublicKeyTypeError::new(identity_public_key.key_type()),
                ))
            }
        }
    }
}

/// Cap on any single allocation `from_bytes` will make while decoding a
/// `QualifiedIdentity` blob. A real identity — including its private keys,
/// DPNS names, and wallet links — is far under this. The cap exists only as a
/// decode-time safety net: bincode's default `NoLimit` config trusts a
/// length-prefixed field's claimed size and pre-allocates it *before* reading
/// anything, so a single flipped bit or a truncated blob can claim gigabytes
/// and abort the process (`handle_alloc_error`, uncatchable, not a
/// `Result::Err`) rather than fail the decode gracefully. `Limit` makes
/// bincode check the claimed size against this cap first and return
/// `DecodeError::LimitExceeded` instead — see
/// `a_length_inflated_collection_prefix_is_rejected_not_preallocated` below
/// for the regression coverage. Encoding is unaffected: this only bounds
/// decode-time allocation and does not change the wire format, so it stays
/// compatible with blobs `to_bytes` already wrote.
const IDENTITY_BLOB_DECODE_LIMIT: usize = 16 * 1024 * 1024; // 16 MiB

/// The key types a DashPay document (contactRequest, contactInfo, profile) is
/// signed with: ECDSA keys, as upstream platform-wallet's DashPay writes
/// require. `ECDSA_HASH160` is taken too, as dashpay/platform#5546 adds it
/// upstream; DET accepted it before, so dropping it would strand identities
/// whose only document key is a hash160 key.
// TODO(upstream): take the key types from platform-wallet's public DashPay
// key selector once it exists, instead of restating them here.
pub const DASHPAY_SIGNING_KEY_TYPES: &[KeyType] =
    &[KeyType::ECDSA_SECP256K1, KeyType::ECDSA_HASH160];

/// The key purposes DPP accepts for a batch of one token transfer or claim,
/// in the order [`QualifiedIdentity::single_token_transition_key`] tries them
/// (`BatchTransitionV1::purpose_requirement`; TRANSFER requires CRITICAL).
const SINGLE_TOKEN_TRANSITION_PURPOSES: [Purpose; 2] = [Purpose::AUTHENTICATION, Purpose::TRANSFER];

/// Whether an identity can sign a token transition on a contract on this
/// device, as [`QualifiedIdentity::single_token_transition_key_status`] and
/// [`QualifiedIdentity::token_action_key_status`] report it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SigningKeyStatus {
    /// The transition's key choice picks a key.
    Usable,
    /// The key choice picks none, but a live key this device holds is bound
    /// to a contract group, which only Platform can match to the contract,
    /// so the user may choose it.
    ManualChoiceOnly,
    /// A private key of a purpose, level and key type the transition takes
    /// is filed, but none can sign it now: each is disabled or expired, bound
    /// to another contract, or its private half is not readable on this
    /// device.
    HeldButUnusable,
    /// No private key of a purpose, level and key type the transition takes
    /// is filed.
    NoneHeld,
}

/// The key a token transition's automatic choice picks and the
/// [`SigningKeyStatus`] that choice gives, from one selection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SigningKeySelection<'a> {
    /// The picked key; `Some` exactly when `status` is
    /// [`SigningKeyStatus::Usable`].
    pub key: Option<&'a IdentityPublicKey>,
    pub status: SigningKeyStatus,
}

/// The bincode configuration [`QualifiedIdentity::from_bytes`] decodes under.
/// Pulled into its own function (rather than inlined at the one call site) so
/// the decode-limit regression test below exercises the *exact* configuration
/// production uses — sharing this function, not a second hand-typed copy of
/// `.with_limit()` — so a future edit that weakens or drops the limit here is
/// caught by that test rather than silently diverging from it.
fn identity_blob_decode_config() -> impl bincode::config::Config {
    bincode::config::standard().with_limit::<{ IDENTITY_BLOB_DECODE_LIMIT }>()
}

impl QualifiedIdentity {
    /// Serializes the QualifiedIdentity to a vector of bytes.
    pub fn to_bytes(&self) -> Vec<u8> {
        bincode::encode_to_vec(self, bincode::config::standard())
            .expect("Failed to encode QualifiedIdentity")
    }

    /// Deserializes a `QualifiedIdentity` from a vector of bytes.
    ///
    /// Returns an error if the blob is corrupted or cannot be decoded.
    /// Callers must stop processing on the first deserialization error rather
    /// than skipping corrupted entries, because identities hold private keys
    /// and balance information — silently ignoring a corrupted identity could
    /// lead to loss of funds.
    ///
    /// Decodes under [`identity_blob_decode_config`] rather than bincode's
    /// unbounded default, so a corrupted or length-inflated blob returns this
    /// `Err` instead of aborting the process.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, String> {
        bincode::decode_from_slice(bytes, identity_blob_decode_config())
            .map(|(identity, _)| identity)
            .map_err(|e| format!("Failed to decode QualifiedIdentity: {}", e))
    }

    /// A loaded voting key that has not been disabled on its voter identity.
    /// A disabled key stays available for history and key management.
    pub fn active_masternode_voting_key(&self) -> Option<&IdentityPublicKey> {
        self.associated_voter_identity
            .as_ref()
            .map(|(_, key)| key)
            .filter(|key| !key.is_disabled())
    }

    /// Whether an enabled voting key and its matching private-key reference are loaded.
    /// Secret availability is checked by the signer at submission time.
    pub fn can_cast_masternode_vote(&self) -> bool {
        self.active_masternode_voting_key()
            .is_some_and(|key| self.can_sign_with(key))
    }

    /// Which masternode/evonode key roles are loaded for this identity.
    ///
    /// Voting presence is signalled by a loaded voter identity
    /// (`associated_voter_identity`) OR any [`Purpose::VOTING`] key; owner by a
    /// [`Purpose::OWNER`] key; payout by a [`Purpose::TRANSFER`] key. Intended
    /// for masternode/evonode identities — a `User` identity may carry a
    /// `TRANSFER` key for withdrawals, which this method would report as
    /// `payout`, so callers must scope it to the Masternodes surface.
    pub fn masternode_key_presence(&self) -> MasternodeKeyPresence {
        let mut presence = MasternodeKeyPresence {
            voting: self.associated_voter_identity.is_some(),
            owner: false,
            payout: false,
        };
        for (public_key, _) in self.private_keys.values() {
            match public_key.identity_public_key.purpose() {
                Purpose::VOTING => presence.voting = true,
                Purpose::OWNER => presence.owner = true,
                Purpose::TRANSFER => presence.payout = true,
                _ => {}
            }
        }
        presence
    }

    /// Which of this identity's key lists publishes `key` — where a private
    /// half for it should be filed.
    ///
    /// Reads the identity's own on-chain records (main, voter, operator),
    /// matching on key id **and** public-key data, so a key id that appears on
    /// two lists with different material cannot be confused. Asked by the Key
    /// Info paste path, to choose a store for a private half the user just
    /// entered, and by role naming, to label a key by the list that publishes
    /// it. A read asks
    /// [`KeyStorage::candidates`](encrypted_key_storage::KeyStorage::candidates)
    /// where the private half actually is, which is not always the same answer.
    ///
    /// [`KeyPlacement::Unknown`] is normal, not an error: a key added locally
    /// is not on any list until its state transition is broadcast.
    pub fn placement_of(&self, key: &IdentityPublicKey) -> KeyPlacement {
        let lists = [
            (
                PrivateKeyTarget::PrivateKeyOnMainIdentity,
                Some(&self.identity),
            ),
            (
                PrivateKeyTarget::PrivateKeyOnVoterIdentity,
                self.associated_voter_identity
                    .as_ref()
                    .map(|(identity, _)| identity),
            ),
            (
                PrivateKeyTarget::PrivateKeyOnOperatorIdentity,
                self.associated_operator_identity
                    .as_ref()
                    .map(|(identity, _)| identity),
            ),
        ];

        let publishing: Vec<PrivateKeyTarget> = lists
            .into_iter()
            .filter_map(|(target, identity)| {
                let published = identity?.public_keys().get(&key.id())?;
                // The same rule `candidates` files a key by. Material alone
                // cannot tell a main identity's voting key from a voter
                // identity's — they can carry identical `data` under one id —
                // so comparing it would call an unambiguous key ambiguous.
                same_key(published, key).then_some(target)
            })
            .collect();

        match publishing.len() {
            0 => KeyPlacement::Unknown,
            1 => KeyPlacement::Resolved(
                publishing
                    .into_iter()
                    .next()
                    .expect("invariant: length checked to be 1"),
            ),
            _ => KeyPlacement::Ambiguous(publishing),
        }
    }

    /// Resolve the 32-byte private key for `key`, wherever its private half is
    /// filed, without ever reading a wallet's parked seed.
    ///
    /// Walks [`KeyStorage::candidates`] and returns the first placement that
    /// actually **yields bytes** — not merely the first that matches. That
    /// distinction is the point: a match can name a
    /// [`PrivateKeyData::InVault`] placeholder whose vault secret is gone,
    /// sitting beside a live entry for the same key under another store. Taking
    /// the first match would report such a key unusable while its bytes are one
    /// probe away.
    ///
    /// The walk is resident-first: placements whose bytes are resident resolve
    /// with no chokepoint access and are tried before vault-backed or
    /// wallet-derived ones, so a sealed copy of a key never puts a password
    /// prompt in front of a sibling placement holding the same bytes in the
    /// clear — the same rule [`KeyStorage::first_live_candidate`] applies
    /// synchronously. Within each group, probe order decides.
    ///
    /// Because the placement is discovered rather than supplied, the vault scope
    /// is built from the store the bytes were **found** under. The map key and
    /// the vault label are one composite address, so a caller cannot be trusted
    /// to pass a target that agrees with the blob — and with this signature it
    /// cannot pass one at all.
    ///
    /// A wallet-derived key ([`PrivateKeyData::AtWalletDerivationPath`]) pulls
    /// its HD seed just-in-time through the [`SecretAccess`] chokepoint and
    /// derives inside the scope; a key that carries its own plaintext
    /// (`Clear`/`AlwaysClear`) resolves with no seed access and no prompt. The
    /// pure [`wallet_seed_hash_for`](KeyStorage::wallet_seed_hash_for) probe
    /// decides which path applies, so the prompt fires only for genuinely
    /// wallet-derived keys.
    ///
    /// Note this fixes *placement*, not *derivation*: an
    /// `AtWalletDerivationPath` entry can be correctly matched here and still
    /// carry a stale path, which is what [`Self::sign_via_hash160_path_scan`]
    /// exists to recover from.
    ///
    /// `Ok(None)` when no placement holds this key. When every candidate failed,
    /// the first failure is returned rather than `None`, so a lone dead entry
    /// still surfaces its own typed error instead of a silent miss. A cancelled
    /// prompt ([`TaskError::SecretPromptCancelled`]) ends the walk immediately
    /// and is itself the error returned, outranking any earlier placement's
    /// mechanical failure — it is the user's answer about this key, and asking
    /// again for the next placement would be one dialog per store.
    ///
    /// [`PrivateKeyData::AtWalletDerivationPath`]: encrypted_key_storage::PrivateKeyData::AtWalletDerivationPath
    /// [`PrivateKeyData::InVault`]: encrypted_key_storage::PrivateKeyData::InVault
    /// [`SecretAccess`]: crate::wallet_backend::SecretAccess
    pub async fn resolve_private_key_bytes(
        &self,
        key: &IdentityPublicKey,
    ) -> Result<Option<ResolvedPrivateKey>, TaskError> {
        let mut first_failure = None;

        // Prompt-free placements first: an entry that is neither vault-backed
        // nor wallet-derived carries its bytes resident and resolves with no
        // chokepoint access, so a sealed copy of the key never puts a password
        // prompt — or its cancellation — in front of a sibling holding the
        // same bytes in the clear. The async mirror of `first_live_candidate`;
        // within each group, probe order.
        let (resident, prompting): (Vec<_>, Vec<_>) =
            self.private_keys.candidates(key).partition(|placement| {
                !self.private_keys.is_in_vault(placement)
                    && self.private_keys.wallet_seed_hash_for(placement).is_none()
            });

        for (target, key_id) in resident.into_iter().chain(prompting) {
            match self.resolve_private_key_bytes_at(target, key_id).await {
                Ok(Some(resolved)) => return Ok(Some(resolved)),
                // This placement holds no usable bytes. Keep looking: another
                // store may hold the same key's live material.
                Ok(None) => {}
                Err(failure) => {
                    // A cancellation answers for the key, not for one store of
                    // it: trying the next candidate would re-ask for what the
                    // user just declined, one dialog per placement — and the
                    // user's decision outranks an earlier placement's
                    // mechanical failure, so it is returned as-is.
                    // `SecretPromptUnavailable` is not a decision but a
                    // property of the host (no window to ask in), so a sibling
                    // placement that needs no prompt is still worth trying.
                    if matches!(failure, TaskError::SecretPromptCancelled) {
                        return Err(failure);
                    }
                    if first_failure.is_none() {
                        first_failure = Some(failure);
                    }
                }
            }
        }

        match first_failure {
            Some(failure) => Err(failure),
            None => Ok(None),
        }
    }

    /// The `ProtocolError` returned when `key` cannot be resolved for signing.
    ///
    /// `ProtocolError` cannot carry a typed source, so the text starts with the
    /// cause's [`SigningKeyUnavailableCause::marker`] for `From<SdkError>` to
    /// recognise. The rest (cause, identity, key and wallet involved) is for
    /// the details panel and logs only; the typed error is logged here in full.
    ///
    /// Intentional, sanctioned exception to the no-string-parsing rule (see AGENTS.md).
    // TODO(upstream): replace with a typed ProtocolError source variant in dashpay/platform
    fn signing_key_unavailable(&self, key: &IdentityPublicKey, cause: &TaskError) -> ProtocolError {
        let identity_id = self.identity.id().to_string(Encoding::Base58);
        let mut seed_hashes: Vec<WalletSeedHash> = self
            .private_keys
            .candidates(key)
            .filter_map(|placement| self.private_keys.wallet_seed_hash_for(&placement))
            .collect();
        seed_hashes.sort_unstable();
        seed_hashes.dedup();
        tracing::warn!(
            identity_id = %identity_id,
            key_id = key.id(),
            purpose = ?key.purpose(),
            wallets = ?seed_hashes.iter().map(hex::encode).collect::<Vec<_>>(),
            error = ?cause,
            "Signing key could not be resolved"
        );

        let mut text = format!(
            "{marker}{cause} This concerns key {key_id} ({purpose}) of identity {identity_id}.",
            marker = SigningKeyUnavailableCause::of(cause).marker(),
            key_id = key.id(),
            purpose = purpose_label(key.purpose()),
        );
        if !seed_hashes.is_empty() {
            let mut names: Vec<String> = Vec::new();
            let mut unnamed_on_device = false;
            for wallet in seed_hashes
                .iter()
                .filter_map(|hash| self.associated_wallets.get(hash))
            {
                let alias = wallet
                    .read()
                    .ok()
                    .and_then(|wallet| wallet.initial_alias.clone())
                    .filter(|alias| !alias.is_empty());
                match alias {
                    Some(alias) => names.push(alias),
                    None => unnamed_on_device = true,
                }
            }
            names.sort();
            names.dedup();
            text.push(' ');
            text.push_str(&signing_wallet_sentence(&names, unnamed_on_device));
        }
        ProtocolError::Generic(text)
    }

    /// Resolve the private key filed at exactly `(target, key_id)`.
    ///
    /// The single-placement step of [`Self::resolve_private_key_bytes`], which
    /// owns the decision of *which* placements to try. Private so no caller can
    /// name a placement itself and reintroduce the map-key/vault-label
    /// disagreement this design removes.
    async fn resolve_private_key_bytes_at(
        &self,
        target: PrivateKeyTarget,
        key_id: KeyID,
    ) -> Result<Option<ResolvedPrivateKey>, TaskError> {
        let resolve_key = (target.clone(), key_id);

        // Vault-backed identity key: fetch the raw bytes per-use through the
        // chokepoint (unprotected fast-path, no prompt). Requires the
        // chokepoint to be wired; without it the key cannot be resolved (the
        // bytes are not resident), so fail closed.
        if self.private_keys.is_in_vault(&resolve_key) {
            let Some(secret_access) = self.secret_access.as_ref() else {
                return Err(TaskError::WalletLocked);
            };
            let Some(public_key) = self.private_keys.public_key_for(&resolve_key).cloned() else {
                return Ok(None);
            };
            let scope = crate::wallet_backend::SecretScope::IdentityKey {
                identity_id: self.identity.id().to_buffer(),
                target,
                key_id,
            };
            return secret_access
                .with_secret(&scope, move |plaintext| {
                    let key = plaintext
                        .expose_identity_key()
                        .ok_or(TaskError::IdentityKeyMissing)?;
                    Ok(Some((public_key, Zeroizing::new(*key))))
                })
                .await;
        }

        match (
            self.secret_access.as_ref(),
            self.private_keys.wallet_seed_hash_for(&resolve_key),
        ) {
            (Some(secret_access), Some(seed_hash)) => {
                let network = self.network;
                let wallets = self
                    .associated_wallets
                    .values()
                    .cloned()
                    .collect::<Vec<_>>();
                secret_access
                    .with_secret(
                        &crate::wallet_backend::SecretScope::HdSeed { seed_hash },
                        |plaintext| {
                            let seed = plaintext.expose_hd_seed().ok_or(TaskError::WalletLocked)?;
                            self.private_keys
                                .get_resolve_with_seed(&resolve_key, &wallets, seed, network)
                                .map_err(|detail| {
                                    tracing::warn!(error = %detail, "Wallet key lookup failed");
                                    TaskError::WalletKeyLookupFailed
                                })
                        },
                    )
                    .await
            }
            // No chokepoint, or a key that carries its own plaintext: resolve
            // seed-free. A wallet-derived key with no chokepoint fails closed
            // inside `get_resolve_local`.
            _ => self
                .private_keys
                .get_resolve_local(&resolve_key)
                .map_err(|detail| {
                    tracing::warn!(error = %detail, "Local key resolution failed");
                    TaskError::WalletKeyLookupFailed
                }),
        }
    }

    /// The seed hash of the wallet DashPay derives contact keys against.
    ///
    /// When an identity has more than one associated wallet, both the
    /// send-side (contact-request xpub) and the receive-side (incoming
    /// address scan) MUST select the *same* wallet, or a contact would pay
    /// into addresses the recipient never scans. `associated_wallets` is a
    /// `BTreeMap<WalletSeedHash, _>`, so the first key is the lowest seed
    /// hash — a stable, content-derived choice that does not depend on
    /// insertion order. Both sides call this one helper so the rule lives in
    /// exactly one place.
    pub fn dashpay_wallet_seed_hash(&self) -> Option<WalletSeedHash> {
        self.associated_wallets.keys().next().copied()
    }

    /// The wallet DashPay derives contact keys against (see
    /// [`Self::dashpay_wallet_seed_hash`] for the selection rule). The
    /// receive side needs the wallet handle to register scanned addresses;
    /// the send side needs only the seed hash. Both resolve to the same
    /// wallet by construction.
    pub fn dashpay_wallet(&self) -> Option<(WalletSeedHash, &Arc<RwLock<Wallet>>)> {
        self.associated_wallets
            .iter()
            .next()
            .map(|(hash, wallet)| (*hash, wallet))
    }

    /// ECDSA_HASH160 recovery scan: when the stored derivation path produces a
    /// public-key hash that disagrees with Platform's, scan identity indices
    /// 0..10 for the path whose derived key matches `platform_key_data`, and
    /// sign `data` with it.
    ///
    /// The HD seed is fetched just-in-time through the [`SecretAccess`]
    /// chokepoint (keyed by the identity's first associated wallet seed hash)
    /// and the whole scan runs inside the closure — the seed is borrowed for
    /// this one operation and zeroizes when the closure returns; it never
    /// enters the model layer by value.
    ///
    /// Returns `Ok(None)` when the chokepoint is not wired or no associated
    /// wallet exists (best-effort recovery — the caller falls back to the
    /// originally resolved key). Chokepoint failures (e.g. a cancelled
    /// passphrase prompt) surface as a [`ProtocolError`].
    #[expect(
        clippy::result_large_err,
        reason = "returns dpp::ProtocolError, an upstream type we cannot shrink"
    )]
    async fn sign_via_hash160_path_scan(
        &self,
        data: &[u8],
        key_id: KeyID,
        platform_key_data: &[u8],
    ) -> Result<Option<BinaryData>, ProtocolError> {
        use dash_sdk::dpp::dashcore::PublicKey;
        use dash_sdk::dpp::dashcore::hashes::{ripemd160, sha256};
        use dash_sdk::dpp::key_wallet::bip32::{DerivationPath as DP, KeyDerivationType};

        let (Some(secret_access), Some(seed_hash)) =
            (self.secret_access.as_ref(), self.dashpay_wallet_seed_hash())
        else {
            return Ok(None);
        };

        let network = self.network;
        // Owned so the closure (`'static`-friendly capture) needs no borrow of
        // `data`/`platform_key_data` across the await.
        let data = data.to_vec();
        let platform_key_data = platform_key_data.to_vec();

        secret_access
            .with_secret(
                &crate::wallet_backend::SecretScope::HdSeed { seed_hash },
                |plaintext| {
                    let Some(seed) = plaintext.expose_hd_seed() else {
                        return Ok(None);
                    };
                    for identity_index in 0..10u32 {
                        let Ok(correct_path) = DP::identity_authentication_path(
                            network,
                            KeyDerivationType::ECDSA,
                            identity_index,
                            key_id,
                        ) else {
                            continue;
                        };
                        let Ok(extended_key) =
                            correct_path.derive_priv_ecdsa_for_master_seed(seed, network)
                        else {
                            continue;
                        };
                        let correct_pubkey = PublicKey::new(extended_key.private_key.public_key());
                        let correct_hash = ripemd160::Hash::hash(
                            sha256::Hash::hash(&correct_pubkey.to_bytes()).as_byte_array(),
                        );
                        if correct_hash.as_byte_array() == platform_key_data.as_slice() {
                            tracing::info!(
                                identity_index = identity_index,
                                key_id = key_id,
                                path = %correct_path,
                                "Using corrected derivation path for signing (found via scan)"
                            );
                            let signature =
                                signer::sign(&data, extended_key.private_key.to_bytes().as_slice())
                                    .map_err(|_| TaskError::EncryptionError {
                                        detail:
                                            "Failed to sign with the recovered derivation path."
                                                .to_string(),
                                    })?;
                            return Ok(Some(BinaryData::from(signature.to_vec())));
                        }
                    }
                    Ok(None)
                },
            )
            .await
            .map_err(|e| ProtocolError::Generic(format!("HASH160 recovery scan failed: {e}")))
    }

    /// Initialize an unnamed node from explicit input, then preferred or first owned DPNS name.
    pub fn initialize_node_alias(
        &mut self,
        explicit_alias: Option<&str>,
        preferred_dpns_name: Option<&str>,
    ) {
        if self.identity_type == IdentityType::User || self.alias.is_some() {
            return;
        }
        self.alias = explicit_alias
            .filter(|name| !name.is_empty())
            .map(str::to_owned)
            .or_else(|| {
                preferred_dpns_name
                    .or_else(|| self.dpns_names.first().map(|name| name.name.as_str()))
                    .map(|name| format!("{name}.dash"))
            });
    }

    /// Return the administrative node alias; legacy User aliases are never exposed.
    pub fn administrative_alias(&self) -> Option<&str> {
        (self.identity_type != IdentityType::User)
            .then_some(self.alias.as_deref())
            .flatten()
    }

    pub fn display_string(&self) -> String {
        self.display_name_label(None)
    }

    /// Resolve the profile name with username and identifier fallbacks.
    ///
    /// The username is the first registered name; hydrated identities list
    /// their main username first. Prefer
    /// [`Self::display_name_label_with_username`] when the main username is known.
    pub fn display_name_label(&self, display_name: Option<&str>) -> String {
        self.display_name_label_with_username(
            display_name,
            self.dpns_names.first().map(|name| name.name.as_str()),
        )
    }

    /// The alias, profile name or given username, or `None` for an identity
    /// that has none of them.
    pub fn name_with_username(
        &self,
        display_name: Option<&str>,
        username: Option<&str>,
    ) -> Option<String> {
        let preferred = self.administrative_alias().or(display_name);
        crate::model::identity_name::display_name_or_username(preferred, username)
    }

    /// Resolve the profile name with the given username and identifier fallbacks.
    pub fn display_name_label_with_username(
        &self,
        display_name: Option<&str>,
        username: Option<&str>,
    ) -> String {
        let preferred = self.administrative_alias().or(display_name);
        crate::model::identity_name::display_label(
            preferred,
            username,
            &self.identity.id().to_string(Encoding::Base58),
        )
    }

    pub fn masternode_payout_address(&self, network: Network) -> Option<Address> {
        self.identity
            .get_first_public_key_matching(
                Purpose::TRANSFER,
                [SecurityLevel::CRITICAL].into(),
                [ECDSA_HASH160, BIP13_SCRIPT_HASH].into(),
                false,
            )
            .and_then(|identity_public_key| {
                let key = identity_public_key.public_key_hash().ok()?;
                if identity_public_key.key_type() == BIP13_SCRIPT_HASH {
                    Some(Address::new(
                        network,
                        Payload::ScriptHash(ScriptHash::from_byte_array(key)),
                    ))
                } else {
                    Some(Address::new(
                        network,
                        Payload::PubkeyHash(PubkeyHash::from_byte_array(key)),
                    ))
                }
            })
    }

    /// The MASTER key to sign an identity update (adding or disabling keys)
    /// with, picked as [`Self::signing_key_now`] picks, so a disabled or
    /// expired master, or one whose private half is not here, is passed over.
    /// Only user identities hold a master key.
    pub fn identity_update_signing_key(&self) -> Option<&IdentityPublicKey> {
        if self.identity_type != IdentityType::User {
            return None;
        }
        self.signing_key_now(KeyRequirements::new(
            Purpose::AUTHENTICATION,
            &[SecurityLevel::MASTER],
            SigningScope::NonBatch,
        ))
    }

    pub fn can_sign_with_master_key(&self) -> Option<&QualifiedIdentityPublicKey> {
        if self.identity_type != IdentityType::User {
            return None;
        }

        // Iterate through the encrypted private keys to check for a valid master key
        for (target, public_key) in self.private_keys.identity_public_keys() {
            if *target == PrivateKeyTarget::PrivateKeyOnMainIdentity
                && public_key.identity_public_key.purpose() == Purpose::AUTHENTICATION
                && public_key.identity_public_key.security_level() == SecurityLevel::MASTER
            {
                return Some(public_key);
            }
        }

        None
    }

    /// The key to sign document transitions on `document_type` with, within
    /// `scope`: a live AUTHENTICATION key of one of `key_types`, at a level the
    /// type accepts ([`document_security_levels`]), whose contract bounds
    /// permit `scope`, in upstream platform-wallet's order (see
    /// [`Self::signing_key_now`]).
    pub fn document_signing_key(
        &self,
        scope: SigningScope<'_>,
        document_type: &DocumentTypeRef,
        key_types: &[KeyType],
    ) -> Option<&IdentityPublicKey> {
        let levels = document_security_levels(*document_type);
        self.signing_key_now(
            KeyRequirements::new(Purpose::AUTHENTICATION, &levels, scope).with_key_types(key_types),
        )
    }

    /// The key to register a username with: a live AUTHENTICATION key of one
    /// of [`DPNS_SIGNING_KEY_TYPES`], at a level both registration documents
    /// (preorder and domain) accept ([`dpns_security_levels`] of
    /// [`dpns_signing_requirement`], the levels the Advanced chooser offers
    /// and the backend checks a chosen key against), whose bounds permit the
    /// DPNS contract as a whole, picked as [`Self::signing_key_now`] picks.
    /// `None` when no key qualifies.
    pub fn username_registration_key(
        &self,
        dpns_contract: &DataContract,
    ) -> Option<&IdentityPublicKey> {
        let levels = dpns_security_levels(dpns_signing_requirement(dpns_contract));
        self.signing_key_now(
            KeyRequirements::new(
                Purpose::AUTHENTICATION,
                &levels,
                SigningScope::ContractWide {
                    contract_id: dpns_contract.id(),
                },
            )
            .with_key_types(DPNS_SIGNING_KEY_TYPES),
        )
    }

    /// The key to sign an action on document type `document_type_name` of
    /// `contract` with: a live AUTHENTICATION key at a level the type accepts
    /// ([`document_security_levels`]), of one of `key_types`, whose bounds
    /// permit that document type, in upstream platform-wallet's order (see
    /// [`Self::signing_key_now`]). `None` when the contract has no such type
    /// or no key qualifies.
    pub fn document_action_signing_key(
        &self,
        contract: &DataContract,
        document_type_name: &str,
        key_types: &[KeyType],
    ) -> Option<&IdentityPublicKey> {
        let document_type = contract.document_type_for_name(document_type_name).ok()?;
        let levels = document_security_levels(document_type);
        self.signing_key_now(
            KeyRequirements::new(
                Purpose::AUTHENTICATION,
                &levels,
                SigningScope::Document {
                    contract_id: contract.id(),
                    document_type_name,
                },
            )
            .with_key_types(key_types),
        )
    }

    /// The key to sign a `document_type_name` DashPay document with: a
    /// [`Self::document_action_signing_key`] of one of
    /// [`DASHPAY_SIGNING_KEY_TYPES`].
    pub fn dashpay_signing_key(
        &self,
        dashpay_contract: &DataContract,
        document_type_name: &str,
    ) -> Option<&IdentityPublicKey> {
        self.document_action_signing_key(
            dashpay_contract,
            document_type_name,
            DASHPAY_SIGNING_KEY_TYPES,
        )
    }

    /// The key as the identity holds it now for `snapshot`, a copy taken
    /// earlier (e.g. stored next to its private half): budget and expiry move
    /// with key limits updates, so the snapshot may be stale. Falls back to
    /// the snapshot when the identity no longer holds the same key.
    pub fn live_public_key<'a>(&'a self, snapshot: &'a IdentityPublicKey) -> &'a IdentityPublicKey {
        self.current_public_key(snapshot).unwrap_or(snapshot)
    }

    /// The key as the identity holds it now for `snapshot`, or `None` when
    /// the identity no longer holds the same key, so nothing it signs can
    /// authorize a transition.
    pub fn current_public_key(&self, snapshot: &IdentityPublicKey) -> Option<&IdentityPublicKey> {
        self.identity
            .public_keys()
            .get(&snapshot.id())
            .filter(|live| encrypted_key_storage::same_key(snapshot, live))
    }

    /// The key to sign with for `requirements` now: the automatic choice of
    /// [`KeyRequirements::select`] among the keys whose private half this
    /// device can obtain ([`Self::holds_obtainable_key`]), so a key filed
    /// under a missing wallet or in the legacy encrypted form is passed over
    /// for the next usable one. Upstream platform-wallet's order: every
    /// qualifying unlimited key before any limited one, then key type, weakest
    /// qualifying security level and key id.
    pub fn signing_key_now(&self, requirements: KeyRequirements<'_>) -> Option<&IdentityPublicKey> {
        requirements.select(&self.identity, &ObtainableKeys(self))
    }

    /// The key to sign a batch of one token transfer or claim on
    /// `contract_id` with: a CRITICAL AUTHENTICATION or TRANSFER key, which
    /// DPP accepts for such a batch. Unlimited keys precede limited keys
    /// across both purposes; within each class AUTHENTICATION comes first.
    pub fn single_token_transition_key(
        &self,
        contract_id: dash_sdk::platform::Identifier,
    ) -> Option<&IdentityPublicKey> {
        use dash_sdk::dpp::identity::identity_public_key::accessors::v1::IdentityPublicKeyGettersV1;

        let scope = SigningScope::ContractWide { contract_id };
        SINGLE_TOKEN_TRANSITION_PURPOSES
            .into_iter()
            .filter_map(|purpose| {
                self.signing_key_now(
                    KeyRequirements::new(purpose, &[SecurityLevel::CRITICAL], scope)
                        .with_key_types(PLATFORM_SIGNING_KEY_TYPES),
                )
            })
            .min_by_key(|key| (key.has_limits(), key.purpose() != Purpose::AUTHENTICATION))
    }

    /// Whether this device can sign a batch of one token transfer or claim on
    /// `contract_id`: the gate in front of the token transfer form, and of
    /// the claim form for a user identity. It opens exactly when
    /// [`Self::single_token_transition_key`] picks a key, so an open form can
    /// always sign; when closed, it tells a missing key apart from keys that
    /// cannot sign here, which need different guidance.
    /// [`SigningKeyStatus::ManualChoiceOnly`] opens it onto the key chooser.
    pub fn single_token_transition_key_status(
        &self,
        contract_id: dash_sdk::platform::Identifier,
    ) -> SigningKeyStatus {
        self.single_token_transition_key_selection(contract_id)
            .status
    }

    /// [`Self::single_token_transition_key`] together with
    /// [`Self::single_token_transition_key_status`], from one selection.
    pub fn single_token_transition_key_selection(
        &self,
        contract_id: dash_sdk::platform::Identifier,
    ) -> SigningKeySelection<'_> {
        let now = now_ms();
        let scope = SigningScope::ContractWide { contract_id };
        let key = self.single_token_transition_key(contract_id);
        let status = if key.is_some() {
            SigningKeyStatus::Usable
        } else if SINGLE_TOKEN_TRANSITION_PURPOSES.into_iter().any(|purpose| {
            self.holds_contract_group_key_for(
                KeyRequirements::new(purpose, &[SecurityLevel::CRITICAL], scope),
                now,
            )
        }) {
            SigningKeyStatus::ManualChoiceOnly
        } else if self.holds_single_token_transition_key() {
            SigningKeyStatus::HeldButUnusable
        } else {
            SigningKeyStatus::NoneHeld
        };
        SigningKeySelection { key, status }
    }

    /// The requirements of a token action on `contract_id` other than a
    /// single transfer or claim (mint, burn, freeze, pause, pricing, purchase,
    /// configuration updates): a CRITICAL AUTHENTICATION key valid for the
    /// token's contract, of a type Platform verifies.
    fn token_action_requirements(
        contract_id: dash_sdk::platform::Identifier,
    ) -> KeyRequirements<'static> {
        KeyRequirements::new(
            Purpose::AUTHENTICATION,
            &[SecurityLevel::CRITICAL],
            SigningScope::ContractWide { contract_id },
        )
    }

    /// The key to sign a token action on `contract_id` with, as
    /// [`Self::signing_key_now`] picks it.
    pub fn token_action_key(
        &self,
        contract_id: dash_sdk::platform::Identifier,
    ) -> Option<&IdentityPublicKey> {
        self.signing_key_now(Self::token_action_requirements(contract_id))
    }

    /// Whether this device can sign a token action on `contract_id`: the gate
    /// in front of the token action forms. It opens exactly when
    /// [`Self::token_action_key`] picks a key, so an open form can always
    /// sign; when closed, it tells a missing key apart from keys that cannot
    /// sign here. [`SigningKeyStatus::ManualChoiceOnly`] opens it onto the key
    /// chooser.
    pub fn token_action_key_status(
        &self,
        contract_id: dash_sdk::platform::Identifier,
    ) -> SigningKeyStatus {
        self.token_action_key_selection(contract_id).status
    }

    /// [`Self::token_action_key`] together with
    /// [`Self::token_action_key_status`], from one selection.
    pub fn token_action_key_selection(
        &self,
        contract_id: dash_sdk::platform::Identifier,
    ) -> SigningKeySelection<'_> {
        let now = now_ms();
        let requirements = Self::token_action_requirements(contract_id);
        let key = self.signing_key_now(requirements);
        let status = if key.is_some() {
            SigningKeyStatus::Usable
        } else if self.holds_contract_group_key_for(requirements, now) {
            SigningKeyStatus::ManualChoiceOnly
        } else if self
            .private_keys
            .identity_public_keys()
            .iter()
            .any(|key_ref| requirements.matches(&key_ref.1.identity_public_key))
        {
            SigningKeyStatus::HeldButUnusable
        } else {
            SigningKeyStatus::NoneHeld
        };
        SigningKeySelection { key, status }
    }

    /// Whether a key matching `requirements`, live at `now`, whose private
    /// half this device can obtain, is bound to a contract group: never
    /// picked automatically, as only Platform can tell whether the group
    /// covers the contract, but the user may choose it.
    fn holds_contract_group_key_for(
        &self,
        requirements: KeyRequirements<'_>,
        now: TimestampMillis,
    ) -> bool {
        use dash_sdk::dpp::identity::identity_public_key::accessors::v1::IdentityPublicKeyGettersV1;
        self.identity.public_keys().values().any(|key| {
            requirements.matches(key)
                && !key.is_disabled()
                && !key.is_expired_at(now)
                && matches!(requirements.scope.bounds_check(key), dash_sdk::dpp::identity::identity_public_key::contract_bounds::BatchedTransitionBoundsCheck::RequiresContractGroupMembership { .. })
                && self.holds_obtainable_key(key)
        })
    }

    /// Whether a private key of a purpose, level and key type
    /// [`Self::single_token_transition_key`] takes is filed for the identity,
    /// whether or not it can sign now.
    fn holds_single_token_transition_key(&self) -> bool {
        self.private_keys
            .identity_public_keys()
            .iter()
            .any(|key_ref| {
                let key = &key_ref.1.identity_public_key;
                SINGLE_TOKEN_TRANSITION_PURPOSES.contains(&key.purpose())
                    && key.security_level() == SecurityLevel::CRITICAL
                    && PLATFORM_SIGNING_KEY_TYPES.contains(&key.key_type())
            })
    }

    /// The key [`KeyRequirements::select`] would pick for `requirements`
    /// now, whether or not this device holds its private half. For
    /// informational lookups only (e.g. pointing the user at a key whose
    /// private half they should load) — never for signing; use
    /// [`Self::signing_key_now`] for that.
    pub fn matching_key_now(
        &self,
        requirements: KeyRequirements<'_>,
    ) -> Option<&IdentityPublicKey> {
        requirements.select(&self.identity, &KeyLookupOnly)
    }

    pub fn available_withdrawal_keys(&self) -> Vec<&QualifiedIdentityPublicKey> {
        let mut keys = vec![];

        // Check the main identity's public keys
        for (target, public_key) in self.private_keys.identity_public_keys() {
            // Platform rejects signing with a disabled key. Rotating a masternode
            // payout address disables the old TRANSFER key and appends a new active
            // one, so a rotated identity holds both — only the active key is signable.
            if public_key.identity_public_key.is_disabled() {
                continue;
            }
            match (self.identity_type, target) {
                (IdentityType::User, PrivateKeyTarget::PrivateKeyOnMainIdentity) => {
                    if public_key.identity_public_key.purpose() == Purpose::TRANSFER {
                        keys.push(public_key);
                    }
                }
                (
                    IdentityType::Masternode | IdentityType::Evonode,
                    PrivateKeyTarget::PrivateKeyOnMainIdentity,
                ) => {
                    if public_key.identity_public_key.purpose() == Purpose::OWNER {
                        keys.push(public_key);
                    }
                    if public_key.identity_public_key.purpose() == Purpose::TRANSFER {
                        keys.push(public_key);
                    }
                }
                _ => {}
            }
        }

        keys
    }

    /// Whether the active role can attempt a withdrawal with this identity:
    /// exactly when [`Self::withdrawal_signing_key`] picks a key, the key the
    /// withdrawal form pre-selects and the backend signs with when none is
    /// chosen, so an open form can always sign.
    ///
    /// Uniform across every role. A Developer-only "any on-chain key"
    /// carve-out previously existed here, but nothing downstream ever accepted
    /// an on-chain-only key for signing, so it only produced an enabled button
    /// that led to a blank or failing withdrawal screen.
    pub fn can_attempt_withdrawal(&self, _role: UserRole) -> bool {
        self.withdrawal_key_status() == SigningKeyStatus::Usable
    }

    /// The purposes a withdrawal from this identity may be signed with, in
    /// preference order: `TRANSFER`, then `OWNER` for a masternode or evonode,
    /// mirroring Platform's `TransferPreferred` selection.
    fn withdrawal_purposes(&self) -> &'static [Purpose] {
        match self.identity_type {
            IdentityType::User => &[Purpose::TRANSFER],
            IdentityType::Masternode | IdentityType::Evonode => {
                &[Purpose::TRANSFER, Purpose::OWNER]
            }
        }
    }

    /// The key to sign a withdrawal with when none is chosen: a live key of
    /// one of [`Self::withdrawal_purposes`] (the first purpose with a usable
    /// key wins), of a type Platform verifies, not bound to a contract (a
    /// withdrawal is not a batch), picked as [`Self::signing_key_now`] picks,
    /// so a key Platform refuses is passed over for the next usable one.
    pub fn withdrawal_signing_key(&self) -> Option<&IdentityPublicKey> {
        let levels = SecurityLevel::full_range();
        self.withdrawal_purposes().iter().find_map(|purpose| {
            self.signing_key_now(KeyRequirements::new(
                *purpose,
                &levels,
                SigningScope::NonBatch,
            ))
        })
    }

    /// Whether this device can sign a withdrawal from this identity: usable
    /// exactly when [`Self::withdrawal_signing_key`] picks a key; when not, it
    /// tells a filed key that cannot sign apart from no filed key at all.
    pub fn withdrawal_key_status(&self) -> SigningKeyStatus {
        if self.withdrawal_signing_key().is_some() {
            SigningKeyStatus::Usable
        } else if self.holds_main_identity_key_of(self.withdrawal_purposes()) {
            SigningKeyStatus::HeldButUnusable
        } else {
            SigningKeyStatus::NoneHeld
        }
    }

    /// Whether a private key of one of `purposes` is filed for the main
    /// identity, whether or not it can sign now.
    fn holds_main_identity_key_of(&self, purposes: &[Purpose]) -> bool {
        self.private_keys
            .identity_public_keys()
            .iter()
            .any(|(target, key)| {
                **target == PrivateKeyTarget::PrivateKeyOnMainIdentity
                    && purposes.contains(&key.identity_public_key.purpose())
            })
    }

    /// Resolves the effective key to sign an identity credit withdrawal,
    /// returning its [`KeyID`].
    ///
    /// `requested` is the caller's explicit key choice, or `None` to take
    /// [`Self::withdrawal_signing_key`]'s choice. Resolution runs against
    /// `self.identity`, which the caller must have refreshed from Platform
    /// first: a key disabled on-chain since the identity was last loaded is
    /// rejected here rather than reaching signing.
    ///
    /// An explicit `requested` id must be a locally held `TRANSFER` or `OWNER`
    /// key ([`Self::available_withdrawal_keys`]) that is active and whose
    /// private half this device can obtain; otherwise it is rejected — never
    /// silently replaced with a different key. Its expiry is not checked: the
    /// key chooser offers an expired key with a warning, and Platform decides
    /// by network time. Returns [`NoUsableWithdrawalKey`] when nothing
    /// eligible remains, so the caller can surface a clear error instead of
    /// letting the SDK pick a key (which would allow a disabled key or an
    /// unintended `OWNER` fallback).
    pub fn resolve_withdrawal_signing_key(
        &self,
        requested: Option<KeyID>,
    ) -> Result<KeyID, NoUsableWithdrawalKey> {
        let Some(requested_id) = requested else {
            return self
                .withdrawal_signing_key()
                .map(|key| key.id())
                .ok_or(NoUsableWithdrawalKey);
        };
        // `available_withdrawal_keys` filters on the stored copy's disabled
        // flag; the extra checks catch a key that was disabled on-chain after
        // this identity was loaded, and one whose private half this device
        // cannot obtain.
        self.available_withdrawal_keys()
            .into_iter()
            .any(|qk| {
                qk.identity_public_key.id() == requested_id
                    && matches!(
                        self.identity.get_public_key_by_id(requested_id),
                        Some(current) if !current.is_disabled()
                    )
                    && self.holds_obtainable_key(&qk.identity_public_key)
            })
            .then_some(requested_id)
            .ok_or(NoUsableWithdrawalKey)
    }

    /// Resolves the output address to pass to a withdrawal, enforcing Platform's
    /// rule that an `OWNER`-key withdrawal must carry no output script and is
    /// routed to the identity's registered payout address.
    ///
    /// For a non-`OWNER` signing key the requested address passes through
    /// unchanged. For an `OWNER` key: a `None` request, or one that already
    /// equals the registered payout address, resolves to `None` (Platform pays
    /// the registered payout address). A request for any other address returns
    /// [`OwnerKeyWithdrawalNotAllowed`] — the owner key cannot pay it, and
    /// silently redirecting to the payout address would send funds elsewhere
    /// than the user asked.
    pub fn resolve_withdrawal_output(
        &self,
        signing_key_purpose: Option<Purpose>,
        requested: Option<Address>,
        network: Network,
    ) -> Result<Option<Address>, OwnerKeyWithdrawalNotAllowed> {
        if signing_key_purpose != Some(Purpose::OWNER) {
            return Ok(requested);
        }
        match requested {
            None => Ok(None),
            Some(address) => {
                if self.masternode_payout_address(network).as_ref() == Some(&address) {
                    Ok(None)
                } else {
                    Err(OwnerKeyWithdrawalNotAllowed)
                }
            }
        }
    }

    /// Index under which this identity's next top-up is recorded: one past the
    /// highest index in the stored history, so a history with gaps never has an
    /// entry replaced. If the highest possible index is already taken, the
    /// lowest free one is used instead.
    pub fn next_top_up_index(&self) -> u32 {
        match self.top_ups.keys().next_back() {
            None => 0,
            Some(highest) => highest.checked_add(1).unwrap_or_else(|| {
                (0..u32::MAX)
                    .find(|index| !self.top_ups.contains_key(index))
                    .unwrap_or(u32::MAX)
            }),
        }
    }

    /// The key to sign a credit transfer with when none is chosen: a live
    /// `TRANSFER` key of a type Platform verifies, not bound to a contract (a
    /// transfer is not a batch), picked as [`Self::signing_key_now`] picks, so
    /// a key Platform refuses is passed over for the next usable one.
    pub fn transfer_signing_key(&self) -> Option<&IdentityPublicKey> {
        self.signing_key_now(KeyRequirements::new(
            Purpose::TRANSFER,
            &SecurityLevel::full_range(),
            SigningScope::NonBatch,
        ))
    }

    /// Whether this device can sign a credit transfer from this identity:
    /// usable exactly when [`Self::transfer_signing_key`] picks a key; when
    /// not, it tells a filed `TRANSFER` key that cannot sign apart from no
    /// filed `TRANSFER` key at all.
    pub fn transfer_key_status(&self) -> SigningKeyStatus {
        if self.transfer_signing_key().is_some() {
            SigningKeyStatus::Usable
        } else if self.holds_main_identity_key_of(&[Purpose::TRANSFER]) {
            SigningKeyStatus::HeldButUnusable
        } else {
            SigningKeyStatus::NoneHeld
        }
    }

    /// Resolves the key to sign an identity credit transfer, returning its
    /// [`KeyID`].
    ///
    /// `requested` is the caller's explicit key choice, or `None` to take
    /// [`Self::transfer_signing_key`]'s choice.
    ///
    /// An explicit `requested` id must be a `TRANSFER` key `self.identity`
    /// lists as active, whose private half this device can obtain
    /// ([`holds_obtainable_key`](Self::holds_obtainable_key)); otherwise it is
    /// rejected — never silently replaced with a different key. Its expiry is
    /// not checked: the key chooser offers an expired key with a warning, and
    /// Platform decides by network time. Returns [`NoUsableTransferKey`] when
    /// nothing usable remains, so the caller can say so instead of letting
    /// the SDK take the identity's first `TRANSFER` key, which may be disabled
    /// or not held here.
    pub fn resolve_transfer_signing_key(
        &self,
        requested: Option<KeyID>,
    ) -> Result<KeyID, NoUsableTransferKey> {
        match requested {
            Some(requested_id) => self
                .identity
                .get_public_key_by_id(requested_id)
                .filter(|key| {
                    key.purpose() == Purpose::TRANSFER
                        && !key.is_disabled()
                        && self.holds_obtainable_key(key)
                }),
            None => self.transfer_signing_key(),
        }
        .map(|key| key.id())
        .ok_or(NoUsableTransferKey)
    }

    /// Whether the private half behind a held key entry can be obtained on this
    /// device. A key kept as a reference into a wallet needs that wallet here. A
    /// locked wallet and a vault or password-protected key count as obtainable:
    /// the app asks for what they need when it signs. A key kept only in the
    /// per-key encrypted format of early versions does not: this version stores
    /// that format but cannot open it, with or without a password.
    ///
    /// Reads which wallets are on this device from `associated_wallets`, so the
    /// record must be one read from the store, not a bare decoded blob.
    pub(crate) fn key_secret_is_obtainable(
        &self,
        data: &encrypted_key_storage::PrivateKeyData,
    ) -> bool {
        use encrypted_key_storage::PrivateKeyData;
        match data {
            PrivateKeyData::AtWalletDerivationPath(path) => {
                self.associated_wallets.contains_key(&path.wallet_seed_hash)
            }
            PrivateKeyData::AlwaysClear(_) | PrivateKeyData::Clear(_) | PrivateKeyData::InVault => {
                true
            }
            PrivateKeyData::Encrypted(_) => false,
        }
    }

    /// Whether this device holds `key` under a placement whose private half it
    /// can obtain. Stricter than [`Signer::can_sign_with`], which also accepts a
    /// key that only refers to a wallet this device does not hold.
    pub(crate) fn holds_obtainable_key(&self, key: &IdentityPublicKey) -> bool {
        self.private_keys.candidates(key).any(|placement| {
            self.private_keys
                .entry_at(&placement)
                .is_some_and(|(_, data)| self.key_secret_is_obtainable(data))
        })
    }

    pub fn available_transfer_keys(&self) -> Vec<&QualifiedIdentityPublicKey> {
        let mut keys = vec![];

        // Check the main identity's public keys
        for (_, public_key) in self.private_keys.identity_public_keys() {
            if public_key.identity_public_key.purpose() == Purpose::TRANSFER {
                keys.push(public_key);
            }
        }

        keys
    }

    /// Authentication-purpose keys whose security level satisfies `predicate`.
    fn authentication_keys_matching(
        &self,
        predicate: impl Fn(SecurityLevel) -> bool,
    ) -> Vec<&QualifiedIdentityPublicKey> {
        self.private_keys
            .identity_public_keys()
            .into_iter()
            .map(|(_, public_key)| public_key)
            .filter(|public_key| {
                public_key.identity_public_key.purpose() == Purpose::AUTHENTICATION
                    && predicate(public_key.identity_public_key.security_level())
            })
            .collect()
    }

    pub fn available_authentication_keys_non_master(&self) -> Vec<&QualifiedIdentityPublicKey> {
        self.authentication_keys_matching(|level| level != SecurityLevel::MASTER)
    }

    pub fn available_authentication_keys_with_critical_security_level(
        &self,
    ) -> Vec<&QualifiedIdentityPublicKey> {
        self.authentication_keys_matching(|level| level == SecurityLevel::CRITICAL)
    }

    pub fn available_authentication_keys(&self) -> Vec<&QualifiedIdentityPublicKey> {
        self.authentication_keys_matching(|_| true)
    }

    /// Returns the wallet info for the first public key that is in a wallet.
    ///
    /// If more than one public key is in a wallet, it returns the first one found.
    ///
    /// ## Returns
    /// A tuple containing the wallet seed hash and the index of the identity in the wallet.
    pub fn determine_wallet_info(&self) -> Result<Option<(WalletSeedHash, u32)>, String> {
        let wallet_info = self
            .private_keys
            .identity_public_keys()
            .into_iter()
            .filter_map(|(_, public_key)| {
                if let Some(wallet_derivation_path) = &public_key.in_wallet_at_derivation_path {
                    let seed_hash = wallet_derivation_path.wallet_seed_hash;
                    let derivation_path = &wallet_derivation_path.derivation_path;
                    // second to last element is the wallet index
                    if derivation_path.len() < 2 {
                        return None; // Not enough elements to get wallet index
                    }
                    // Get the wallet index from the second to last element
                    let wallet_index = match derivation_path[derivation_path.len() - 2] {
                        ChildNumber::Hardened { index } => Some(index),
                        ChildNumber::Normal { index } => Some(index),
                        _ => {
                            tracing::debug!(
                                ?derivation_path,
                                "determine wallet: unexpected derivation path format, skipping key"
                            );
                            None
                        }
                    }?;
                    // consistency check; if we get a different index here, this is non-recoverable error and we should panic
                    // to avoid unexpected behavior and loss of access to private keys
                    if self.wallet_index.is_some_and(|v| v != wallet_index) {
                        panic!(
                            "Inconsistent wallet index found: {:?} vs {:?}",
                            self.wallet_index, wallet_index
                        );
                    };
                    Some((seed_hash, wallet_index))
                } else {
                    None
                }
            })
            .next();

        Ok(wallet_info)
    }
}

/// Where a key's private half is filed, and where a new one belongs.
///
/// The shape under test throughout is a `Purpose::VOTING` key on the **main**
/// identity: real (`masternode_key_presence` reads it as voting readiness on its
/// own) and the one shape no purpose-derived answer can place, since deriving
/// from the purpose sends every voting key to the voter identity.
#[cfg(test)]
mod key_placement_tests {
    use super::*;
    use crate::context::test_support::identity_public_key;
    use crate::model::qualified_identity::encrypted_key_storage::PrivateKeyData;
    use crate::model::qualified_identity::key_placement::{KeyPlacement, PROBE_ORDER};
    use dash_sdk::dpp::identity::identity_public_key::accessors::v0::IdentityPublicKeySettersV0;
    use dash_sdk::dpp::version::PlatformVersion;
    use dash_sdk::platform::Identifier;

    const MAIN: PrivateKeyTarget = PrivateKeyTarget::PrivateKeyOnMainIdentity;
    const VOTER: PrivateKeyTarget = PrivateKeyTarget::PrivateKeyOnVoterIdentity;
    const OPERATOR: PrivateKeyTarget = PrivateKeyTarget::PrivateKeyOnOperatorIdentity;

    /// A key whose `data()` is derived from `material`, so two keys sharing an
    /// id can still be told apart the way the resolver tells them apart.
    fn key(id: KeyID, purpose: Purpose, material: u8) -> IdentityPublicKey {
        identity_public_key(
            id,
            purpose,
            SecurityLevel::HIGH,
            KeyType::ECDSA_HASH160,
            BinaryData::new(vec![material; 20]),
        )
    }

    /// An identity publishing `published`, holding the private halves in `held`.
    fn qi(
        published: &[IdentityPublicKey],
        voter: Option<&[IdentityPublicKey]>,
        held: &[(PrivateKeyTarget, IdentityPublicKey, PrivateKeyData)],
    ) -> QualifiedIdentity {
        let pv = PlatformVersion::latest();
        let build = |keys: &[IdentityPublicKey], id: u8| {
            Identity::new_with_id_and_keys(
                Identifier::from([id; 32]),
                keys.iter().map(|k| (k.id(), k.clone())).collect(),
                pv,
            )
            .expect("identity")
        };

        let mut private_keys = KeyStorage::default();
        for (target, key, data) in held {
            private_keys.insert_at(
                (target.clone(), key.id()),
                (QualifiedIdentityPublicKey::from(key.clone()), data.clone()),
            );
        }

        QualifiedIdentity {
            identity: build(published, 1),
            associated_voter_identity: voter.map(|keys| {
                let voter_identity = build(keys, 2);
                let first = keys.first().expect("a voter list has a key").clone();
                (voter_identity, first)
            }),
            associated_operator_identity: None,
            associated_owner_key_id: None,
            identity_type: IdentityType::Masternode,
            alias: None,
            private_keys,
            dpns_names: vec![],
            associated_wallets: BTreeMap::new(),
            secret_access: None,
            wallet_index: None,
            top_ups: BTreeMap::new(),
            status: IdentityStatus::Active,
            network: Network::Testnet,
        }
    }

    fn clear(bytes: u8) -> PrivateKeyData {
        PrivateKeyData::Clear(crate::test_support::keys::labelled_secret(
            "qualified_identity::clear",
            bytes.into(),
        ))
    }

    /// T1 — the defect. A `VOTING` key on the main identity, its private half
    /// filed under `Main`, which is where the authoritative loader
    /// (`load_identity`) puts a main-identity key. Deriving the store from the
    /// purpose looks under `Voter` and misses it, so the key cannot sign. The
    /// resolver must find it.
    #[test]
    fn voting_key_on_the_main_identity_is_found_where_the_loader_files_it() {
        let voting = key(3, Purpose::VOTING, 0xAA);
        let identity = qi(
            std::slice::from_ref(&voting),
            None,
            &[(MAIN, voting.clone(), clear(0x11))],
        );

        assert_eq!(
            identity
                .private_keys
                .candidates(&voting)
                .collect::<Vec<_>>(),
            vec![(MAIN, 3)],
            "a main-identity voting key's private half is filed under Main"
        );
    }

    /// Two keys can share both `id` and `data` — a main identity's voting key
    /// and a linked voter identity's key — leaving `purpose` as the only thing
    /// telling them apart. Matching on material alone would report one as held
    /// on the strength of the other's private half, and a delete aimed at one
    /// would take the other with it.
    #[test]
    fn two_keys_sharing_id_and_material_are_told_apart_by_purpose() {
        let voting = key(0, Purpose::VOTING, 0xAA);
        let auth = key(0, Purpose::AUTHENTICATION, 0xAA);
        assert_eq!(voting.data(), auth.data(), "the fixture shares material");

        let identity = qi(
            std::slice::from_ref(&voting),
            None,
            &[(VOTER, voting.clone(), clear(0x11))],
        );

        assert_eq!(
            identity
                .private_keys
                .candidates(&voting)
                .collect::<Vec<_>>(),
            vec![(VOTER, 0)],
        );
        assert!(
            identity.private_keys.candidates(&auth).next().is_none(),
            "an occupied slot proves nothing about whose material is in it",
        );
    }

    /// `disabled_at` is the one field Platform lets move on a V0 key.
    /// The stored copy is a snapshot from when the private half was saved, so a
    /// key disabled on chain since then must still match — disabling a key does
    /// not remove its private half from this device.
    #[test]
    fn a_key_disabled_since_it_was_saved_is_still_found() {
        let active = key(1, Purpose::AUTHENTICATION, 0xBB);
        let mut disabled = identity_public_key(
            1,
            Purpose::AUTHENTICATION,
            SecurityLevel::HIGH,
            KeyType::ECDSA_HASH160,
            vec![0xBB; 20],
        );
        disabled.set_disabled_at(1);

        // Stored while active; the live key is the disabled one.
        let identity = qi(
            std::slice::from_ref(&disabled),
            None,
            &[(MAIN, active, clear(0x22))],
        );

        assert_eq!(
            identity
                .private_keys
                .candidates(&disabled)
                .collect::<Vec<_>>(),
            vec![(MAIN, 1)],
            "a key this device holds stays held after being disabled on chain",
        );
    }

    /// T2 — the migration constraint. The same key filed under `Voter` by an
    /// older build must stay findable. This is what makes the change safe to
    /// ship without moving anyone's key material.
    #[test]
    fn a_voting_key_an_older_build_filed_under_voter_stays_findable() {
        let voting = key(3, Purpose::VOTING, 0xAA);
        let identity = qi(
            std::slice::from_ref(&voting),
            None,
            &[(VOTER, voting.clone(), clear(0x11))],
        );

        assert_eq!(
            identity
                .private_keys
                .candidates(&voting)
                .collect::<Vec<_>>(),
            vec![(VOTER, 3)],
            "material filed under the legacy convention is still reachable"
        );
    }

    /// T3 — the mirror defect. A non-voting key on a voter identity: deriving
    /// from the purpose looks under `Main` and misses it.
    #[test]
    fn an_authentication_key_on_the_voter_identity_is_found() {
        let auth = key(0, Purpose::AUTHENTICATION, 0xBB);
        let identity = qi(
            &[],
            Some(std::slice::from_ref(&auth)),
            &[(VOTER, auth.clone(), clear(0x22))],
        );

        assert_eq!(
            identity.private_keys.candidates(&auth).collect::<Vec<_>>(),
            vec![(VOTER, 0)],
        );
    }

    /// T4 — the collision. The voter and main id spaces overlap, so id 0 can
    /// name two different keys. Matching on the id alone picks whichever the
    /// derived target names, which is how a delete lands on the wrong key.
    /// Candidates must select on material, returning only the requested key.
    #[test]
    fn two_different_keys_sharing_an_id_are_never_confused() {
        let on_main = key(0, Purpose::AUTHENTICATION, 0xAA);
        let on_voter = key(0, Purpose::VOTING, 0xBB);
        let identity = qi(
            std::slice::from_ref(&on_main),
            Some(std::slice::from_ref(&on_voter)),
            &[
                (MAIN, on_main.clone(), clear(0x11)),
                (VOTER, on_voter.clone(), clear(0x22)),
            ],
        );

        assert_eq!(
            identity
                .private_keys
                .candidates(&on_main)
                .collect::<Vec<_>>(),
            vec![(MAIN, 0)],
            "the main-identity key resolves only to its own entry"
        );
        assert_eq!(
            identity
                .private_keys
                .candidates(&on_voter)
                .collect::<Vec<_>>(),
            vec![(VOTER, 0)],
            "the voter-identity key resolves only to its own entry"
        );
    }

    /// T6 — determinism. The same material filed under two stores yields both
    /// candidates in [`PROBE_ORDER`], never in whatever order the map iterates.
    #[test]
    fn duplicate_placements_are_returned_in_probe_order() {
        let voting = key(1, Purpose::VOTING, 0xAA);
        let identity = qi(
            std::slice::from_ref(&voting),
            None,
            &[
                (VOTER, voting.clone(), clear(0x11)),
                (MAIN, voting.clone(), clear(0x11)),
                (OPERATOR, voting.clone(), clear(0x11)),
            ],
        );

        assert_eq!(
            identity
                .private_keys
                .candidates(&voting)
                .collect::<Vec<_>>(),
            vec![(MAIN, 1), (VOTER, 1), (OPERATOR, 1)],
            "candidates follow the fixed probe order"
        );
        assert_eq!(
            PROBE_ORDER,
            [MAIN, VOTER, OPERATOR],
            "probe order is the documented one"
        );
    }

    /// T7 — the load-bearing assumption. Every writer copies the on-chain key
    /// into the entry, so the stored public half is the same record the caller
    /// later presents. An entry whose material disagrees is not this key, and
    /// must not be offered as a candidate — that is what keeps the material
    /// match from resolving someone else's secret.
    #[test]
    fn an_entry_whose_material_disagrees_is_not_a_candidate() {
        let requested = key(2, Purpose::AUTHENTICATION, 0xAA);
        let impostor = key(2, Purpose::AUTHENTICATION, 0xCC);
        let identity = qi(
            std::slice::from_ref(&requested),
            None,
            &[(MAIN, impostor, clear(0x33))],
        );

        assert!(
            identity
                .private_keys
                .candidates(&requested)
                .next()
                .is_none(),
            "a same-id entry holding different material is not this key"
        );
    }

    /// T9 — legacy reach. Nothing in this app writes
    /// `PrivateKeyOnOperatorIdentity` any more, but a v0.9.3-era blob can carry
    /// one. Dropping it from the probe order would strand exactly those keys.
    #[test]
    fn an_operator_filed_key_from_a_legacy_blob_stays_reachable() {
        let owner = key(0, Purpose::OWNER, 0xDD);
        let identity = qi(
            std::slice::from_ref(&owner),
            None,
            &[(OPERATOR, owner.clone(), clear(0x44))],
        );

        assert_eq!(
            identity.private_keys.candidates(&owner).collect::<Vec<_>>(),
            vec![(OPERATOR, 0)],
        );
    }

    /// A key with no private half held yields no candidates — absence is not an
    /// error, and must not fall back to some other key.
    #[test]
    fn a_key_whose_private_half_is_not_held_yields_nothing() {
        let published = key(0, Purpose::AUTHENTICATION, 0xAA);
        let identity = qi(std::slice::from_ref(&published), None, &[]);

        assert!(
            identity
                .private_keys
                .candidates(&published)
                .next()
                .is_none()
        );
    }

    /// `placement_of` answers the *other* question: where a new private half
    /// belongs. For a voting key published on the main identity that is `Main`,
    /// which is exactly where the purpose derivation would not have put it.
    #[test]
    fn placement_of_reads_the_identitys_own_lists() {
        let on_main = key(3, Purpose::VOTING, 0xAA);
        let on_voter = key(0, Purpose::VOTING, 0xBB);
        let identity = qi(
            std::slice::from_ref(&on_main),
            Some(std::slice::from_ref(&on_voter)),
            &[],
        );

        assert_eq!(
            identity.placement_of(&on_main),
            KeyPlacement::Resolved(MAIN),
            "a voting key published on the main identity belongs to Main"
        );
        assert_eq!(
            identity.placement_of(&on_voter),
            KeyPlacement::Resolved(VOTER),
        );
    }

    /// A key on no list is `Unknown`, not a guess. Normal for a locally-added
    /// key whose state transition has not been broadcast — `add_key_to_identity`
    /// inserts before it builds the transition, so this is the steady state
    /// there, and asserting a placement at that moment would fire on every add.
    #[test]
    fn a_key_on_no_list_is_unknown_rather_than_defaulted() {
        let published = key(0, Purpose::AUTHENTICATION, 0xAA);
        let fresh = key(7, Purpose::AUTHENTICATION, 0xEE);
        let identity = qi(&[published], None, &[]);

        assert_eq!(identity.placement_of(&fresh), KeyPlacement::Unknown);
        assert_eq!(identity.placement_of(&fresh).resolved(), None);
    }

    /// Two keys can share an id *and* their material and still be two keys —
    /// `purpose` is what tells a main identity's voting key from a voter
    /// identity's. Comparing material alone reports both lists as publishing
    /// one key, so the paste path would refuse to file a key whose placement
    /// was never in doubt.
    #[test]
    fn two_keys_sharing_id_and_material_are_placed_by_purpose() {
        let on_main = key(0, Purpose::VOTING, 0xAA);
        let on_voter = key(0, Purpose::AUTHENTICATION, 0xAA);
        assert_eq!(
            on_main.data(),
            on_voter.data(),
            "the fixture shares material"
        );

        let identity = qi(
            std::slice::from_ref(&on_main),
            Some(std::slice::from_ref(&on_voter)),
            &[],
        );

        assert_eq!(
            identity.placement_of(&on_main),
            KeyPlacement::Resolved(MAIN),
            "the main identity's voting key belongs to Main, not to both lists"
        );
        assert_eq!(
            identity.placement_of(&on_voter),
            KeyPlacement::Resolved(VOTER),
        );
    }

    /// A key disabled on chain since its private half was saved is still the
    /// same key, so its placement is still answerable — `disabled_at` is the
    /// one field Platform lets move on a V0 key.
    #[test]
    fn a_key_disabled_since_it_was_saved_still_has_a_placement() {
        let saved = key(2, Purpose::AUTHENTICATION, 0xAA);
        let mut disabled = saved.clone();
        disabled.set_disabled_at(1_700_000_000);
        let identity = qi(std::slice::from_ref(&disabled), None, &[]);

        assert_eq!(identity.placement_of(&saved), KeyPlacement::Resolved(MAIN));
    }

    /// The same key published on two lists is `Ambiguous` — reported, never
    /// silently collapsed to one of them.
    #[test]
    fn a_key_published_on_two_lists_is_ambiguous() {
        let shared = key(0, Purpose::VOTING, 0xAA);
        let identity = qi(
            std::slice::from_ref(&shared),
            Some(std::slice::from_ref(&shared)),
            &[],
        );

        assert_eq!(
            identity.placement_of(&shared),
            KeyPlacement::Ambiguous(vec![MAIN, VOTER]),
        );
        assert_eq!(identity.placement_of(&shared).resolved(), None);
    }
}

/// Whether a key that is held can actually be used.
///
/// The regression lock for the failure this change exists to prevent: a key the
/// app accepted and saved, that no signing path could ever find, because the
/// writer and the reader disagreed about which store it went into. Both
/// placements are covered, so the two can never drift apart again in either
/// direction.
#[cfg(test)]
mod key_resolution_tests {
    use super::*;
    use crate::context::test_support::identity_public_key;
    use crate::model::qualified_identity::encrypted_key_storage::PrivateKeyData;
    use dash_sdk::dpp::version::PlatformVersion;
    use dash_sdk::platform::Identifier;

    const MAIN: PrivateKeyTarget = PrivateKeyTarget::PrivateKeyOnMainIdentity;
    const VOTER: PrivateKeyTarget = PrivateKeyTarget::PrivateKeyOnVoterIdentity;

    fn voting_key(id: KeyID) -> IdentityPublicKey {
        identity_public_key(
            id,
            Purpose::VOTING,
            SecurityLevel::HIGH,
            KeyType::ECDSA_HASH160,
            BinaryData::new(vec![0xAA; 20]),
        )
    }

    /// A masternode publishing `key` on its MAIN identity, with a private-half
    /// entry per `placements` — enough to build the divergent and duplicate
    /// shapes a real install can contain.
    fn masternode_with(
        key: &IdentityPublicKey,
        placements: &[(PrivateKeyTarget, PrivateKeyData)],
    ) -> QualifiedIdentity {
        let pv = PlatformVersion::latest();
        let identity = Identity::new_with_id_and_keys(
            Identifier::from([1u8; 32]),
            BTreeMap::from([(key.id(), key.clone())]),
            pv,
        )
        .expect("identity");

        let mut private_keys = KeyStorage::default();
        for (target, data) in placements {
            private_keys.insert_at(
                (target.clone(), key.id()),
                (QualifiedIdentityPublicKey::from(key.clone()), data.clone()),
            );
        }

        QualifiedIdentity {
            identity,
            associated_voter_identity: None,
            associated_operator_identity: None,
            associated_owner_key_id: None,
            identity_type: IdentityType::Masternode,
            alias: None,
            private_keys,
            dpns_names: vec![],
            associated_wallets: BTreeMap::new(),
            secret_access: None,
            wallet_index: None,
            top_ups: BTreeMap::new(),
            status: IdentityStatus::Active,
            network: Network::Testnet,
        }
    }

    #[tokio::test]
    async fn bls_signing_preserves_the_previous_sdk_basic_signature_bytes() {
        // Generated with the previous pin's blsful Basic signer using this synthetic key.
        // The key is fixed because the expected signature below depends on it:
        // a golden vector, exempt from runtime key generation.
        let secret = [0x11; 32];
        let public = bls::SecretKey::from_be_bytes(&secret).unwrap().public_key();
        let key = identity_public_key(
            3,
            Purpose::AUTHENTICATION,
            SecurityLevel::HIGH,
            KeyType::BLS12_381,
            BinaryData::new(public.to_bytes().to_vec()),
        );
        let identity = masternode_with(&key, &[(MAIN, PrivateKeyData::Clear(secret))]);
        let signature = identity
            .sign(&key, b"DET BLS adapter parity")
            .await
            .unwrap();
        assert_eq!(
            hex::encode(signature.as_slice()),
            "94765bd6758b7cd55024a38dc591f3090e9535d97a94ae7674239c559b4733e64dcae72c3d50d96788dfb0475e921bd608410c7a556ab0fab22f9ceb15139c54f8cf8a34e3900f7ab58c6497d3e9b7f6e04445237da30cf635550276eb981c45"
        );
        let invalid = masternode_with(&key, &[(MAIN, PrivateKeyData::Clear([0; 32]))]);
        assert!(invalid.sign(&key, b"DET BLS adapter parity").await.is_err());
    }

    /// T0 — a `Purpose::VOTING` key on the main identity must be signable
    /// wherever its private half is filed. Held under `Main` is what the
    /// authoritative loader writes and what the structural target names; held
    /// under `Voter` is what older builds wrote. A signing path that only looks
    /// in one of the two reports a saved key as unusable.
    #[tokio::test]
    async fn a_held_voting_key_on_the_main_identity_is_signable_under_either_placement() {
        let key = voting_key(3);
        let secret = crate::test_support::keys::secret_bytes();

        for filed_under in [MAIN, VOTER] {
            let identity = masternode_with(
                &key,
                &[(filed_under.clone(), PrivateKeyData::Clear(secret))],
            );

            assert!(
                identity.can_sign_with(&key),
                "a held voting key filed under {filed_under:?} must report as signable",
            );

            let (_, resolved) = identity
                .resolve_private_key_bytes(&key)
                .await
                .expect("resolution must not fail")
                .unwrap_or_else(|| {
                    panic!("a held voting key filed under {filed_under:?} must yield its bytes")
                });
            assert_eq!(
                *resolved, secret,
                "the bytes resolved are the ones filed under {filed_under:?}",
            );
        }
    }

    #[tokio::test]
    async fn a_held_v1_key_resolves_after_refresh_raises_its_budget() {
        use dash_sdk::dpp::identity::identity_public_key::accessors::v1::IdentityPublicKeyGettersV1;

        let secret = crate::test_support::keys::secret_bytes();
        let private_key =
            dash_sdk::dpp::dashcore::PrivateKey::from_byte_array(&secret, Network::Testnet)
                .expect("valid private key");
        let saved = identity_public_key(
            3,
            Purpose::AUTHENTICATION,
            SecurityLevel::HIGH,
            KeyType::ECDSA_SECP256K1,
            private_key.public_key().to_bytes(),
        )
        .with_limits(Some(1_000), None);
        let mut stored = masternode_with(&saved, &[(MAIN, PrivateKeyData::Clear(secret))]);
        let held = stored.private_keys.entry_at(&(MAIN, saved.id())).cloned();
        let mut fetched = stored.identity.clone();
        fetched.add_public_key(saved.clone().with_limits(Some(5_000), None));

        // refresh_identity replaces only the published identity, retaining the private-key snapshot.
        stored.identity = crate::wallet_backend::fold_fetched_identity(
            &stored.identity,
            &fetched,
            &dash_sdk::dapi_grpc::platform::v0::ResponseMetadata {
                height: 10,
                ..Default::default()
            },
        );

        let refreshed = stored.identity.get_public_key_by_id(saved.id()).unwrap();
        assert_eq!(refreshed.total_budget(), Some(5_000));
        assert_eq!(
            stored.private_keys.entry_at(&(MAIN, saved.id())),
            held.as_ref()
        );
        let (snapshot, resolved) = stored
            .resolve_private_key_bytes(refreshed)
            .await
            .expect("resolution succeeds after refresh")
            .expect("the held private key is still found");
        assert_eq!(snapshot.identity_public_key.total_budget(), Some(1_000));
        assert_eq!(*resolved, secret);
    }

    /// T5 — the fallthrough rule. A vault placeholder whose secret is gone can
    /// sit beside a live entry for the same key under another store. A resolver
    /// that stopped at the first *matching* placement would report the key
    /// unusable with its bytes one probe away; it must return the first
    /// placement that actually yields bytes.
    #[tokio::test]
    async fn a_dead_vault_placeholder_falls_through_to_a_live_placement() {
        let key = voting_key(0);
        let secret = crate::test_support::keys::secret_bytes();
        // Main is probed first and holds an InVault placeholder with no
        // chokepoint wired, so it cannot produce bytes.
        let identity = masternode_with(
            &key,
            &[
                (MAIN, PrivateKeyData::InVault),
                (VOTER, PrivateKeyData::Clear(secret)),
            ],
        );

        let (_, resolved) = identity
            .resolve_private_key_bytes(&key)
            .await
            .expect("a live placement exists, so resolution must not fail")
            .expect("the live placement must be found");
        assert_eq!(
            *resolved, secret,
            "resolution falls through the dead placeholder to the live bytes",
        );
    }

    /// The other half of the fallthrough rule: with nothing to fall through to,
    /// a dead placement keeps surfacing its own typed error. Degrading it to
    /// `Ok(None)` would turn a recoverable "your key is in the vault and the
    /// vault is not open" into a silent "you never had that key".
    #[tokio::test]
    async fn a_lone_dead_placement_surfaces_its_error_rather_than_absence() {
        let key = voting_key(0);
        let identity = masternode_with(&key, &[(MAIN, PrivateKeyData::InVault)]);

        let error = identity
            .resolve_private_key_bytes(&key)
            .await
            .expect_err("a vault-backed key with no chokepoint cannot resolve");
        assert!(
            matches!(error, TaskError::WalletLocked),
            "expected the vault-unavailable error, got {error:?}",
        );
    }

    /// Cancelling the password prompt answers for the key, not for one of the
    /// stores it happens to be filed under. Carrying on to the next candidate
    /// re-asks for the key the user just declined to unlock — one dialog per
    /// placement, each looking like the app ignored the last answer.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cancelling_the_prompt_stops_asking_for_the_same_key() {
        use crate::wallet_backend::secret_prompt::test_support::{ScriptedAnswer, TestPrompt};
        use crate::wallet_backend::secret_seam::SecretSeam;
        use crate::wallet_backend::single_key::open_secret_store;
        use crate::wallet_backend::{SecretAccess, SecretScope};
        use platform_wallet_storage::secrets::{
            SecretBytes, SecretString, WalletId as SecretWalletId,
        };

        let key = voting_key(0);
        // The id `masternode_with` builds its identity under.
        let identity_id = [1u8; 32];

        let dir = tempfile::tempdir().expect("tempdir");
        let store =
            Arc::new(open_secret_store(&dir.path().join("secrets.pwsvault")).expect("open vault"));
        // Sealed Tier-2 under both placements: either one alone would prompt,
        // so the prompt count is what tells stopping from carrying on.
        for target in [MAIN, VOTER] {
            SecretSeam::new(&store)
                .put_secret_protected(
                    &SecretWalletId::from(identity_id),
                    &SecretScope::identity_key_label(&target, key.id()),
                    &SecretBytes::from_slice(&crate::test_support::keys::secret_bytes()),
                    &SecretString::new("the-object-password"),
                )
                .expect("seal the identity key");
        }

        let prompt = Arc::new(TestPrompt::new([
            ScriptedAnswer::Cancel,
            ScriptedAnswer::Cancel,
        ]));
        let mut identity = masternode_with(
            &key,
            &[
                (MAIN, PrivateKeyData::InVault),
                (VOTER, PrivateKeyData::InVault),
            ],
        );
        identity.secret_access = Some(SecretAccess::new(store, prompt.clone(), Network::Testnet));

        let error = identity
            .resolve_private_key_bytes(&key)
            .await
            .expect_err("a cancelled prompt resolves nothing");
        assert!(
            matches!(error, TaskError::SecretPromptCancelled),
            "the user's refusal is what surfaces, got {error:?}",
        );
        assert_eq!(
            prompt.ask_count(),
            1,
            "one refusal ends the attempt; it must not open the next placement's prompt",
        );
    }

    /// The cancellation is the answer that surfaces even when an earlier
    /// placement already failed for a mechanical reason. A dead placeholder
    /// probed ahead of a sealed placement must not have its failure reported
    /// over the user's own refusal — the user dismissed a password prompt and
    /// would otherwise be told the key is missing from this device.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_cancellation_outranks_an_earlier_placements_failure() {
        use crate::wallet_backend::secret_prompt::test_support::{ScriptedAnswer, TestPrompt};
        use crate::wallet_backend::secret_seam::SecretSeam;
        use crate::wallet_backend::single_key::open_secret_store;
        use crate::wallet_backend::{SecretAccess, SecretScope};
        use platform_wallet_storage::secrets::{
            SecretBytes, SecretString, WalletId as SecretWalletId,
        };

        let key = voting_key(0);
        // The id `masternode_with` builds its identity under.
        let identity_id = [1u8; 32];

        let dir = tempfile::tempdir().expect("tempdir");
        let store =
            Arc::new(open_secret_store(&dir.path().join("secrets.pwsvault")).expect("open vault"));
        // Only the second-probed placement is sealed (Tier-2, so it prompts).
        // The first-probed placement is a dead placeholder: an `InVault` entry
        // with no vault secret behind it, which fails without a prompt.
        SecretSeam::new(&store)
            .put_secret_protected(
                &SecretWalletId::from(identity_id),
                &SecretScope::identity_key_label(&VOTER, key.id()),
                &SecretBytes::from_slice(&crate::test_support::keys::secret_bytes()),
                &SecretString::new("the-object-password"),
            )
            .expect("seal the identity key");

        let prompt = Arc::new(TestPrompt::new([ScriptedAnswer::Cancel]));
        let mut identity = masternode_with(
            &key,
            &[
                (MAIN, PrivateKeyData::InVault),
                (VOTER, PrivateKeyData::InVault),
            ],
        );
        identity.secret_access = Some(SecretAccess::new(store, prompt.clone(), Network::Testnet));

        let error = identity
            .resolve_private_key_bytes(&key)
            .await
            .expect_err("a cancelled prompt resolves nothing");
        assert!(
            matches!(error, TaskError::SecretPromptCancelled),
            "the user's refusal outranks the dead placeholder's failure, got {error:?}",
        );
        assert_eq!(
            prompt.ask_count(),
            1,
            "only the sealed placement prompts; the dead placeholder must not",
        );
    }

    /// A prompt belongs only to a sealed copy of a key. When a sibling
    /// placement holds the same key's bytes in the clear, that copy resolves
    /// with no vault access — so probing the sealed copy first would put a
    /// password dialog, and its cancellation, in front of bytes the identity
    /// already holds. The walk must take prompt-free placements first: the
    /// resident-first rule `first_live_candidate` applies synchronously.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_resident_sibling_resolves_without_prompting_for_a_sealed_copy() {
        use crate::wallet_backend::secret_prompt::test_support::{ScriptedAnswer, TestPrompt};
        use crate::wallet_backend::secret_seam::SecretSeam;
        use crate::wallet_backend::single_key::open_secret_store;
        use crate::wallet_backend::{SecretAccess, SecretScope};
        use platform_wallet_storage::secrets::{
            SecretBytes, SecretString, WalletId as SecretWalletId,
        };

        let key = voting_key(0);
        // The id `masternode_with` builds its identity under.
        let identity_id = [1u8; 32];
        let secret = crate::test_support::keys::secret_bytes();

        let dir = tempfile::tempdir().expect("tempdir");
        let store =
            Arc::new(open_secret_store(&dir.path().join("secrets.pwsvault")).expect("open vault"));
        // Main — probed first — is sealed Tier-2, so resolving it opens a
        // password prompt. Voter carries the same key in the clear.
        SecretSeam::new(&store)
            .put_secret_protected(
                &SecretWalletId::from(identity_id),
                &SecretScope::identity_key_label(&MAIN, key.id()),
                &SecretBytes::from_slice(&crate::test_support::keys::secret_bytes()),
                &SecretString::new("the-object-password"),
            )
            .expect("seal the identity key");

        // Scripted to cancel, so a walk that opens the sealed copy's prompt
        // fails loudly instead of quietly answering it.
        let prompt = Arc::new(TestPrompt::new([ScriptedAnswer::Cancel]));
        let mut identity = masternode_with(
            &key,
            &[
                (MAIN, PrivateKeyData::InVault),
                (VOTER, PrivateKeyData::Clear(secret)),
            ],
        );
        identity.secret_access = Some(SecretAccess::new(store, prompt.clone(), Network::Testnet));

        let (_, resolved) = identity
            .resolve_private_key_bytes(&key)
            .await
            .expect("a prompt-free copy exists, so resolution must not fail")
            .expect("the resident copy must be found");
        assert_eq!(*resolved, secret, "the resident bytes are the ones served");
        assert_eq!(
            prompt.ask_count(),
            0,
            "a key held in the clear must resolve without any prompt",
        );
    }

    /// A key this identity holds no private half for resolves to `None` — an
    /// absence, not an error, and never another key's material.
    #[tokio::test]
    async fn a_key_with_no_placement_resolves_to_absence() {
        let key = voting_key(0);
        let identity = masternode_with(&key, &[]);

        assert!(
            identity
                .resolve_private_key_bytes(&key)
                .await
                .expect("absence is not a failure")
                .is_none()
        );
        assert!(!identity.can_sign_with(&key));
    }

    /// A wallet-derived key whose wallet seed is gone from this device, wired
    /// to a real (empty) vault — the shape a removed or never-migrated wallet
    /// leaves behind.
    fn identity_with_orphaned_wallet_key(
        key: &IdentityPublicKey,
        seed_hash: WalletSeedHash,
        dir: &std::path::Path,
    ) -> QualifiedIdentity {
        use crate::model::qualified_identity::encrypted_key_storage::WalletDerivationPath;
        use crate::wallet_backend::SecretAccess;
        use crate::wallet_backend::secret_prompt::test_support::TestPrompt;
        use crate::wallet_backend::single_key::open_secret_store;

        let mut identity = masternode_with(
            key,
            &[(
                MAIN,
                PrivateKeyData::AtWalletDerivationPath(WalletDerivationPath {
                    wallet_seed_hash: seed_hash,
                    derivation_path: Default::default(),
                }),
            )],
        );
        let store = Arc::new(open_secret_store(&dir.join("secrets.pwsvault")).expect("vault"));
        identity.secret_access = Some(SecretAccess::new(
            store,
            Arc::new(TestPrompt::never()),
            Network::Testnet,
        ));
        identity
    }

    /// Signing with a key whose wallet seed is missing must reach the caller as
    /// its dedicated variant with a fixed banner, while the identity, key and
    /// wallet stay available in the details. No task scope is involved, so
    /// this holds for any caller, spawned subtasks included.
    #[tokio::test]
    async fn signing_with_a_missing_wallet_seed_surfaces_the_typed_error() {
        let key = voting_key(4);
        let seed_hash = [0x7D; 32];
        let dir = tempfile::tempdir().expect("tempdir");
        let identity = identity_with_orphaned_wallet_key(&key, seed_hash, dir.path());

        let protocol_error = identity
            .sign(&key, b"payload")
            .await
            .expect_err("no seed, no signature");
        let error = TaskError::from(dash_sdk::Error::Protocol(protocol_error));

        assert!(
            matches!(error, TaskError::IdentitySigningWalletSecretMissing { .. }),
            "expected IdentitySigningWalletSecretMissing, got {error:?}"
        );
        let message = error.to_string();
        assert!(message.contains("recovery phrase"), "{message}");
        assert!(
            message.contains("Restore from Previous Version"),
            "{message}"
        );
        assert!(!message.contains("[det:"), "{message}");
        let identity_id = Identifier::from([1u8; 32]).to_string(Encoding::Base58);
        assert!(
            !message.contains(&identity_id),
            "the banner is fixed text: {message}"
        );

        let details = format!("{error:?}");
        assert!(details.contains(&identity_id), "{details}");
        assert!(details.contains("key 4 (voting)"), "{details}");
        assert!(
            details.contains("The key comes from a wallet that is not on this device."),
            "{details}"
        );
        assert!(
            !details.contains(&hex::encode(seed_hash)),
            "the raw seed hash stays out of the details: {details}"
        );
    }

    /// An unnamed wallet that is loaded must not be reported as missing from
    /// this device; only an absent wallet is.
    #[test]
    fn signing_wallet_sentence_distinguishes_unnamed_from_absent() {
        assert_eq!(
            signing_wallet_sentence(&[], true),
            "The key comes from an unnamed wallet on this device."
        );
        assert_eq!(
            signing_wallet_sentence(&[], false),
            "The key comes from a wallet that is not on this device."
        );
        assert_eq!(
            signing_wallet_sentence(&["Main".to_string()], true),
            "The key comes from the wallet Main."
        );
    }
}

#[cfg(test)]
mod masternode_key_presence_tests {
    use super::*;
    use crate::context::test_support::identity_public_key;
    use crate::model::qualified_identity::encrypted_key_storage::PrivateKeyData;
    use dash_sdk::dpp::platform_value::BinaryData;
    use dash_sdk::dpp::version::PlatformVersion;
    use dash_sdk::platform::Identifier;

    /// Build a main-identity public key with an explicit purpose. Only the
    /// purpose is read by [`QualifiedIdentity::masternode_key_presence`]; the
    /// key type and data are inert placeholders.
    fn key_with_purpose(id: KeyID, purpose: Purpose) -> IdentityPublicKey {
        identity_public_key(
            id,
            purpose,
            SecurityLevel::HIGH,
            KeyType::ECDSA_HASH160,
            BinaryData::new(vec![0u8; 20]),
        )
    }

    /// Assemble a masternode-shaped `QualifiedIdentity`: `voting` attaches a
    /// voter identity; each purpose in `main_key_purposes` becomes a
    /// main-identity key.
    fn qi_with(voting: bool, main_key_purposes: &[Purpose]) -> QualifiedIdentity {
        let pv = PlatformVersion::latest();
        let identity =
            Identity::create_basic_identity(Identifier::from([1u8; 32]), pv).expect("identity");

        let mut ks = KeyStorage::default();
        for (i, purpose) in main_key_purposes.iter().enumerate() {
            let key = key_with_purpose(i as KeyID, *purpose);
            ks.insert_at(
                (PrivateKeyTarget::PrivateKeyOnMainIdentity, key.id()),
                (
                    QualifiedIdentityPublicKey::from(key),
                    PrivateKeyData::Clear([0u8; 32]),
                ),
            );
        }

        let associated_voter_identity = voting.then(|| {
            let voter = Identity::create_basic_identity(Identifier::from([2u8; 32]), pv)
                .expect("voter identity");
            let voting_key = key_with_purpose(0, Purpose::VOTING);
            (voter, voting_key)
        });

        QualifiedIdentity {
            identity,
            associated_voter_identity,
            associated_operator_identity: None,
            associated_owner_key_id: None,
            identity_type: IdentityType::Masternode,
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

    /// TC-FR3-08 — all eight bit-combinations of {Voting, Owner, Payout} are
    /// reported exactly, with all-off and all-on distinct from partial states.
    #[test]
    fn tc_fr3_08_all_vop_combinations() {
        for mask in 0u8..8 {
            let voting = mask & 0b100 != 0;
            let owner = mask & 0b010 != 0;
            let payout = mask & 0b001 != 0;

            let mut purposes = Vec::new();
            if owner {
                purposes.push(Purpose::OWNER);
            }
            if payout {
                purposes.push(Purpose::TRANSFER);
            }

            let presence = qi_with(voting, &purposes).masternode_key_presence();
            assert_eq!(
                presence,
                MasternodeKeyPresence {
                    voting,
                    owner,
                    payout,
                },
                "mask {mask:03b} (V={voting} O={owner} P={payout}) misreported"
            );
        }
    }

    /// A `Purpose::VOTING` key on the main identity signals voting readiness
    /// even without a separately loaded voter identity.
    #[test]
    fn voting_purpose_key_counts_as_voting_present() {
        let presence = qi_with(false, &[Purpose::VOTING]).masternode_key_presence();
        assert!(presence.voting);
        assert!(!presence.owner);
        assert!(!presence.payout);
    }

    /// A node loaded read-only (no keys, no voter identity) reports every role
    /// absent.
    #[test]
    fn read_only_node_has_no_keys() {
        let presence = qi_with(false, &[]).masternode_key_presence();
        assert_eq!(presence, MasternodeKeyPresence::default());
    }

    /// VOTE-TC-013: only a loaded voter identity satisfies the vote submission
    /// path. A read-only node, and a node carrying nothing but a `VOTING`-purpose
    /// main key, must both be refused before a vote is composed.
    #[test]
    fn review_regression_only_a_loaded_voter_identity_can_cast_a_masternode_vote() {
        assert!(!qi_with(true, &[]).can_cast_masternode_vote());
        assert!(!qi_with(false, &[]).can_cast_masternode_vote());
        assert!(!qi_with(false, &[Purpose::VOTING]).can_cast_masternode_vote());
        let mut identity = qi_with(true, &[]);
        let key = identity
            .associated_voter_identity
            .as_ref()
            .unwrap()
            .1
            .clone();
        identity.private_keys.insert_at(
            (PrivateKeyTarget::PrivateKeyOnVoterIdentity, key.id()),
            (
                QualifiedIdentityPublicKey::from(key),
                PrivateKeyData::InVault,
            ),
        );
        assert!(
            identity.can_cast_masternode_vote(),
            "protected references remain eligible for the signer to unlock"
        );
        identity.private_keys = KeyStorage::default();
        assert!(!identity.can_cast_masternode_vote());
    }
}

#[cfg(test)]
pub(crate) mod withdrawal_key_tests {
    use super::*;
    use crate::model::qualified_identity::encrypted_key_storage::{KeyStorage, PrivateKeyData};
    use dash_sdk::dpp::identity::identity_public_key::accessors::v0::IdentityPublicKeySettersV0;
    use dash_sdk::dpp::version::PlatformVersion;
    use dash_sdk::platform::Identifier;

    /// A CRITICAL `purpose` key of a type Platform verifies (ECDSA secp256k1),
    /// derived from `id` so two calls with the same id build the same key.
    pub(crate) fn key(id: KeyID, purpose: Purpose) -> IdentityPublicKey {
        let (mut k, _) = IdentityPublicKey::random_ecdsa_critical_level_authentication_key(
            id,
            Some(id as u64),
            PlatformVersion::latest(),
        )
        .expect("a random ECDSA key");
        k.set_purpose(purpose);
        k
    }

    pub(crate) fn build_identity(
        identity_type: IdentityType,
        on_chain: Vec<IdentityPublicKey>,
        with_private: Vec<IdentityPublicKey>,
    ) -> QualifiedIdentity {
        let public_keys: BTreeMap<KeyID, IdentityPublicKey> =
            on_chain.into_iter().map(|k| (k.id(), k)).collect();
        let identity = Identity::new_with_id_and_keys(
            Identifier::random(),
            public_keys,
            PlatformVersion::latest(),
        )
        .expect("identity");

        let mut private_keys = BTreeMap::new();
        for k in with_private {
            private_keys.insert(
                (PrivateKeyTarget::PrivateKeyOnMainIdentity, k.id()),
                (
                    QualifiedIdentityPublicKey::from(k),
                    PrivateKeyData::Clear([0u8; 32]),
                ),
            );
        }

        QualifiedIdentity {
            identity,
            associated_voter_identity: None,
            associated_operator_identity: None,
            associated_owner_key_id: None,
            identity_type,
            alias: None,
            private_keys: KeyStorage::from(private_keys),
            dpns_names: vec![],
            associated_wallets: BTreeMap::new(),
            secret_access: None,
            wallet_index: None,
            top_ups: BTreeMap::new(),
            status: IdentityStatus::Active,
            network: Network::Testnet,
        }
    }

    /// Repro for the withdraw key-selection bug: a TRANSFER key that exists
    /// on-chain but whose private material is not held locally must never be
    /// pre-selected — the signer cannot use it.
    #[test]
    fn ghost_transfer_key_is_not_selected() {
        let transfer = key(1, Purpose::TRANSFER);
        let qi = build_identity(IdentityType::User, vec![transfer], vec![]);
        assert!(qi.withdrawal_signing_key().is_none());
    }

    /// Regression: the withdraw screen's "Check Owner Key" / "Check Payout
    /// Address Key" buttons render exactly when no signable key is held, so
    /// their lookup must still find a public-only key.
    #[test]
    fn a_public_only_owner_key_is_found_for_information_but_not_for_signing() {
        let owner = key(2, Purpose::OWNER);
        let transfer = key(3, Purpose::TRANSFER);
        let qi = build_identity(IdentityType::Masternode, vec![owner, transfer], vec![]);
        let levels = SecurityLevel::full_range();
        let requirements = |purpose| KeyRequirements::new(purpose, &levels, SigningScope::NonBatch);

        assert!(qi.signing_key_now(requirements(Purpose::OWNER)).is_none());
        assert_eq!(
            qi.matching_key_now(requirements(Purpose::OWNER))
                .map(|k| k.id()),
            Some(2)
        );
        assert_eq!(
            qi.matching_key_now(requirements(Purpose::TRANSFER))
                .map(|k| k.id()),
            Some(3)
        );
    }

    #[test]
    fn private_backed_transfer_key_is_selected() {
        let transfer = key(1, Purpose::TRANSFER);
        let qi = build_identity(IdentityType::User, vec![transfer.clone()], vec![transfer]);
        let selected = qi.withdrawal_signing_key().expect("a key");
        assert_eq!(selected.id(), 1);
        assert_eq!(selected.purpose(), Purpose::TRANSFER);
    }

    #[test]
    fn owner_key_is_used_as_fallback_when_no_transfer() {
        let owner = key(2, Purpose::OWNER);
        let qi = build_identity(IdentityType::Masternode, vec![owner.clone()], vec![owner]);
        let selected = qi.withdrawal_signing_key().expect("a key");
        assert_eq!(selected.id(), 2);
        assert_eq!(selected.purpose(), Purpose::OWNER);
    }

    #[test]
    fn transfer_key_is_preferred_over_owner() {
        let owner = key(2, Purpose::OWNER);
        let transfer = key(1, Purpose::TRANSFER);
        let qi = build_identity(
            IdentityType::Masternode,
            vec![owner.clone(), transfer.clone()],
            vec![owner, transfer],
        );
        let selected = qi.withdrawal_signing_key().expect("a key");
        assert_eq!(selected.purpose(), Purpose::TRANSFER);
    }

    pub(crate) fn disabled_key(id: KeyID, purpose: Purpose) -> IdentityPublicKey {
        let mut k = key(id, purpose);
        k.set_disabled_at(1);
        k
    }

    /// Repro for the withdrawal disabled-key bug: rotating a masternode payout
    /// address disables the original `TRANSFER` key (id 0) and appends a new
    /// active one at a higher id. The disabled key must be skipped so the
    /// withdrawal signs with the active key Platform still accepts.
    #[test]
    fn disabled_transfer_key_is_skipped_for_active() {
        let disabled = disabled_key(0, Purpose::TRANSFER);
        let active = key(1, Purpose::TRANSFER);
        let qi = build_identity(
            IdentityType::Masternode,
            vec![disabled.clone(), active.clone()],
            vec![disabled, active],
        );
        let selected = qi.withdrawal_signing_key().expect("a key");
        assert_eq!(selected.id(), 1);
        assert!(!selected.is_disabled());
    }

    #[test]
    fn available_withdrawal_keys_excludes_disabled() {
        let disabled = disabled_key(0, Purpose::TRANSFER);
        let active = key(1, Purpose::TRANSFER);
        let qi = build_identity(
            IdentityType::Masternode,
            vec![disabled.clone(), active.clone()],
            vec![disabled, active],
        );
        let ids: Vec<KeyID> = qi
            .available_withdrawal_keys()
            .iter()
            .map(|qk| qk.identity_public_key.id())
            .collect();
        assert_eq!(ids, vec![1]);
    }

    /// An on-chain-only key (no local private material) can never be used to
    /// sign a withdrawal (see `resolve_withdrawal_signing_key`), for any
    /// role — including Developer. Enabling the gate for it previously led
    /// `WithdrawalScreen` to a blank or failing screen.
    #[test]
    fn can_attempt_withdrawal_ignores_on_chain_only_keys_for_every_role() {
        let without_keys = build_identity(IdentityType::User, vec![], vec![]);
        let authentication = key(1, Purpose::AUTHENTICATION);
        let on_chain_only = build_identity(IdentityType::User, vec![authentication], vec![]);

        for role in [UserRole::Everyday, UserRole::Power, UserRole::Developer] {
            assert!(!without_keys.can_attempt_withdrawal(role));
            assert!(
                !on_chain_only.can_attempt_withdrawal(role),
                "on-chain-only AUTHENTICATION key must not enable withdrawal for {role:?}"
            );
        }
    }

    #[test]
    fn can_attempt_withdrawal_uses_local_withdrawal_keys_for_every_role() {
        let transfer = key(2, Purpose::TRANSFER);
        let locally_signable =
            build_identity(IdentityType::User, vec![transfer.clone()], vec![transfer]);

        for role in [UserRole::Everyday, UserRole::Power, UserRole::Developer] {
            assert!(locally_signable.can_attempt_withdrawal(role));
        }
    }

    /// A wholly disabled key set leaves no signable withdrawal key.
    #[test]
    fn all_disabled_yields_no_withdrawal_key() {
        let disabled = disabled_key(0, Purpose::TRANSFER);
        let qi = build_identity(
            IdentityType::Masternode,
            vec![disabled.clone()],
            vec![disabled],
        );
        assert!(qi.withdrawal_signing_key().is_none());
        assert!(qi.available_withdrawal_keys().is_empty());
    }

    /// A loaded enabled TRANSFER key is preferred over a lower-id OWNER key, so
    /// an arbitrary-address withdrawal never defaults to the OWNER key (which
    /// Platform rejects when an output script is present).
    #[test]
    fn active_transfer_preferred_over_lower_id_owner() {
        let disabled_transfer = disabled_key(0, Purpose::TRANSFER);
        let owner = key(1, Purpose::OWNER);
        let active_transfer = key(2, Purpose::TRANSFER);
        let qi = build_identity(
            IdentityType::Masternode,
            vec![
                disabled_transfer.clone(),
                owner.clone(),
                active_transfer.clone(),
            ],
            vec![disabled_transfer, owner, active_transfer],
        );
        let selected = qi.withdrawal_signing_key().expect("a key");
        assert_eq!(selected.id(), 2);
        assert_eq!(selected.purpose(), Purpose::TRANSFER);
    }

    /// Auto-select (no explicit id) resolves the active TRANSFER key, matching
    /// the SDK's `TransferPreferred` intent but restricted to keys the signer
    /// can actually use.
    #[test]
    fn resolve_signing_key_auto_selects_active_transfer() {
        let transfer = key(1, Purpose::TRANSFER);
        let qi = build_identity(IdentityType::User, vec![transfer.clone()], vec![transfer]);
        assert_eq!(qi.resolve_withdrawal_signing_key(None), Ok(1));
    }

    /// A key active in the stored copy but disabled in the refreshed on-chain
    /// identity must not be auto-selected — the exact case the SDK's own
    /// selection would sign with and fail. The active key is chosen instead.
    #[test]
    fn resolve_signing_key_skips_key_disabled_after_refresh() {
        // On-chain (refreshed): id 1 disabled, id 2 active.
        // Stored copy: both look active (stale) — the resolver must consult the
        // refreshed identity, not the stored disabled flag.
        let qi = build_identity(
            IdentityType::User,
            vec![
                disabled_key(1, Purpose::TRANSFER),
                key(2, Purpose::TRANSFER),
            ],
            vec![key(1, Purpose::TRANSFER), key(2, Purpose::TRANSFER)],
        );
        assert_eq!(qi.resolve_withdrawal_signing_key(None), Ok(2));
    }

    /// An explicitly requested key that is disabled on-chain after refresh is
    /// rejected, never silently swapped for another key.
    #[test]
    fn resolve_signing_key_rejects_explicit_disabled_key() {
        let qi = build_identity(
            IdentityType::User,
            vec![
                disabled_key(1, Purpose::TRANSFER),
                key(2, Purpose::TRANSFER),
            ],
            vec![key(1, Purpose::TRANSFER), key(2, Purpose::TRANSFER)],
        );
        assert_eq!(
            qi.resolve_withdrawal_signing_key(Some(1)),
            Err(NoUsableWithdrawalKey)
        );
    }

    /// An explicitly requested key the signer does not hold locally is rejected.
    #[test]
    fn resolve_signing_key_rejects_unknown_explicit_key() {
        let transfer = key(1, Purpose::TRANSFER);
        let qi = build_identity(IdentityType::User, vec![transfer.clone()], vec![transfer]);
        assert_eq!(
            qi.resolve_withdrawal_signing_key(Some(99)),
            Err(NoUsableWithdrawalKey)
        );
    }

    /// A valid explicit request resolves to that same key.
    #[test]
    fn resolve_signing_key_honors_valid_explicit_request() {
        let owner = key(1, Purpose::OWNER);
        let transfer = key(2, Purpose::TRANSFER);
        let qi = build_identity(
            IdentityType::Masternode,
            vec![owner.clone(), transfer.clone()],
            vec![owner, transfer],
        );
        assert_eq!(qi.resolve_withdrawal_signing_key(Some(1)), Ok(1));
    }

    /// With no usable key at all, resolution fails so the caller surfaces a
    /// clear error instead of the SDK picking a key that cannot sign.
    #[test]
    fn resolve_signing_key_errors_when_none_usable() {
        let ghost = key(1, Purpose::TRANSFER);
        // On-chain only; no private material held.
        let qi = build_identity(IdentityType::User, vec![ghost], vec![]);
        assert_eq!(
            qi.resolve_withdrawal_signing_key(None),
            Err(NoUsableWithdrawalKey)
        );
    }

    /// An earlier disabled `TRANSFER` key must not win over a later active
    /// one: the network rejects a transfer signed with a disabled key.
    #[test]
    fn transfer_key_resolution_skips_a_disabled_earlier_key() {
        let disabled = disabled_key(0, Purpose::TRANSFER);
        let active = key(1, Purpose::TRANSFER);
        let qi = build_identity(
            IdentityType::User,
            vec![disabled.clone(), active.clone()],
            vec![disabled, active],
        );
        assert_eq!(qi.resolve_transfer_signing_key(None), Ok(1));
    }

    /// A partial import holds only a later key; the earlier on-chain key the
    /// signer has no private half for must be passed over.
    #[test]
    fn transfer_key_resolution_uses_the_only_locally_held_key() {
        let not_imported = key(3, Purpose::TRANSFER);
        let imported = key(5, Purpose::TRANSFER);
        let qi = build_identity(
            IdentityType::User,
            vec![not_imported, imported.clone()],
            vec![imported],
        );
        assert_eq!(qi.resolve_transfer_signing_key(None), Ok(5));
    }

    /// A key held only as a reference into a wallet needs that wallet on this
    /// device: without it nothing here can produce the private half, so a later
    /// key whose material is here must sign instead.
    #[test]
    fn transfer_key_resolution_skips_a_key_whose_wallet_is_not_on_this_device() {
        let from_missing_wallet = key(1, Purpose::TRANSFER);
        let imported = key(2, Purpose::TRANSFER);
        let mut qi = build_identity(
            IdentityType::User,
            vec![from_missing_wallet, imported.clone()],
            vec![imported],
        );
        crate::context::test_support::hold_as_wallet_reference(&mut qi, 1, [0x5A; 32]);
        assert_eq!(qi.resolve_transfer_signing_key(None), Ok(2));
        assert_eq!(
            qi.resolve_transfer_signing_key(Some(1)),
            Err(NoUsableTransferKey),
            "an explicit choice of the key without its wallet is refused, not replaced"
        );
    }

    /// The wallet only has to be on this device. A locked one still counts: the
    /// app asks for its password when it signs.
    #[test]
    fn transfer_key_resolution_uses_a_wallet_key_once_its_wallet_is_on_this_device() {
        let mut wallet = crate::model::wallet::test_support::open_wallet();
        let seed_hash = wallet.seed_hash();
        let mut qi = build_identity(IdentityType::User, vec![key(1, Purpose::TRANSFER)], vec![]);
        crate::context::test_support::hold_as_wallet_reference(&mut qi, 1, seed_hash);
        assert_eq!(
            qi.resolve_transfer_signing_key(None),
            Err(NoUsableTransferKey)
        );

        wallet.wallet_seed.close();
        assert!(!wallet.is_open(), "the fixture wallet must be locked");
        qi.associated_wallets
            .insert(seed_hash, Arc::new(RwLock::new(wallet)));
        assert_eq!(qi.resolve_transfer_signing_key(None), Ok(1));
    }

    /// A key kept only in the per-key encrypted format of early versions cannot
    /// be opened by this version, with or without a password, so it cannot sign.
    #[test]
    fn transfer_key_resolution_skips_a_key_held_only_in_the_legacy_encrypted_format() {
        use crate::context::test_support::hold_as_legacy_encrypted;
        let legacy = key(1, Purpose::TRANSFER);
        let imported = key(2, Purpose::TRANSFER);
        let mut qi = build_identity(
            IdentityType::User,
            vec![legacy.clone(), imported.clone()],
            vec![imported],
        );
        hold_as_legacy_encrypted(&mut qi, 1);
        assert_eq!(qi.resolve_transfer_signing_key(None), Ok(2));
        assert_eq!(
            qi.resolve_transfer_signing_key(Some(1)),
            Err(NoUsableTransferKey),
            "an explicit choice of the key that cannot be opened is refused, not replaced"
        );

        let mut only_legacy = build_identity(IdentityType::User, vec![legacy], vec![]);
        hold_as_legacy_encrypted(&mut only_legacy, 1);
        assert_eq!(
            only_legacy.resolve_transfer_signing_key(None),
            Err(NoUsableTransferKey)
        );
    }

    /// The legacy format rules out one way of holding a key, not the key: a
    /// password-protected key in the vault signs, and so does a key that is
    /// also held in a way this version can read.
    #[test]
    fn transfer_key_resolution_keeps_a_vault_key_and_a_key_also_held_readably() {
        use crate::context::test_support::hold_as_legacy_encrypted;
        let transfer = key(1, Purpose::TRANSFER);

        let mut in_vault = build_identity(IdentityType::User, vec![transfer.clone()], vec![]);
        in_vault.private_keys.insert_at(
            (PrivateKeyTarget::PrivateKeyOnMainIdentity, 1),
            (transfer.clone().into(), PrivateKeyData::InVault),
        );
        assert_eq!(in_vault.resolve_transfer_signing_key(None), Ok(1));

        let mut held_twice = build_identity(IdentityType::User, vec![transfer.clone()], vec![]);
        hold_as_legacy_encrypted(&mut held_twice, 1);
        held_twice.private_keys.insert_at(
            (PrivateKeyTarget::PrivateKeyOnVoterIdentity, 1),
            (transfer.into(), PrivateKeyData::Clear([0u8; 32])),
        );
        assert_eq!(held_twice.resolve_transfer_signing_key(None), Ok(1));
    }

    /// A withdrawal is signed under the same rule as a transfer: a key that
    /// only refers to a wallet this device does not hold, or that is kept only
    /// in the legacy encrypted format, is passed over for one that can sign.
    #[test]
    fn withdrawal_key_resolution_skips_keys_whose_private_half_cannot_be_obtained() {
        use crate::context::test_support::{hold_as_legacy_encrypted, hold_as_wallet_reference};
        let from_missing_wallet = key(1, Purpose::TRANSFER);
        let legacy = key(2, Purpose::TRANSFER);
        let imported = key(3, Purpose::TRANSFER);
        let mut qi = build_identity(
            IdentityType::User,
            vec![
                from_missing_wallet.clone(),
                legacy.clone(),
                imported.clone(),
            ],
            vec![imported],
        );
        hold_as_wallet_reference(&mut qi, 1, [0x5A; 32]);
        hold_as_legacy_encrypted(&mut qi, 2);
        assert_eq!(qi.resolve_withdrawal_signing_key(None), Ok(3));
        for unusable in [1, 2] {
            assert_eq!(
                qi.resolve_withdrawal_signing_key(Some(unusable)),
                Err(NoUsableWithdrawalKey),
                "key {unusable} cannot sign and must not be accepted when asked for"
            );
        }

        let mut none_usable = build_identity(
            IdentityType::User,
            vec![from_missing_wallet, legacy],
            vec![],
        );
        hold_as_wallet_reference(&mut none_usable, 1, [0x5A; 32]);
        hold_as_legacy_encrypted(&mut none_usable, 2);
        assert_eq!(
            none_usable.resolve_withdrawal_signing_key(None),
            Err(NoUsableWithdrawalKey)
        );
    }

    /// A key disabled on the network after its private half was stored here is
    /// not usable, even though the stored copy still looks active.
    #[test]
    fn transfer_key_resolution_rejects_a_key_disabled_since_it_was_stored() {
        let stored = key(1, Purpose::TRANSFER);
        let qi = build_identity(
            IdentityType::User,
            vec![disabled_key(1, Purpose::TRANSFER)],
            vec![stored],
        );
        assert_eq!(
            qi.resolve_transfer_signing_key(None),
            Err(NoUsableTransferKey)
        );
    }

    /// Only a `TRANSFER` key may sign a transfer; an `OWNER` or
    /// `AUTHENTICATION` key held here is never a fallback.
    #[test]
    fn transfer_key_resolution_never_falls_back_to_another_purpose() {
        let owner = key(1, Purpose::OWNER);
        let authentication = key(2, Purpose::AUTHENTICATION);
        let qi = build_identity(
            IdentityType::Masternode,
            vec![owner.clone(), authentication.clone()],
            vec![owner, authentication],
        );
        assert_eq!(
            qi.resolve_transfer_signing_key(None),
            Err(NoUsableTransferKey)
        );
    }

    /// An explicit choice is honoured when usable and refused otherwise — it
    /// is never silently replaced with a different key.
    #[test]
    fn transfer_key_resolution_honours_or_refuses_an_explicit_key() {
        let disabled = disabled_key(0, Purpose::TRANSFER);
        let first = key(1, Purpose::TRANSFER);
        let second = key(2, Purpose::TRANSFER);
        let not_imported = key(3, Purpose::TRANSFER);
        let qi = build_identity(
            IdentityType::User,
            vec![
                disabled.clone(),
                first.clone(),
                second.clone(),
                not_imported,
            ],
            vec![disabled, first, second],
        );
        assert_eq!(qi.resolve_transfer_signing_key(Some(2)), Ok(2));
        for unusable in [0, 3, 99] {
            assert_eq!(
                qi.resolve_transfer_signing_key(Some(unusable)),
                Err(NoUsableTransferKey),
                "key {unusable} cannot sign and must not be swapped for another"
            );
        }
    }

    #[test]
    fn transfer_key_resolution_errors_when_no_key_is_held() {
        let qi = build_identity(IdentityType::User, vec![key(1, Purpose::TRANSFER)], vec![]);
        assert_eq!(
            qi.resolve_transfer_signing_key(None),
            Err(NoUsableTransferKey)
        );
    }

    /// Keys Platform refuses for a credit transfer or withdrawal, each with id
    /// 1: expired, and of a type Platform does not verify. Contract bounds are
    /// not among the refusals: they limit only AUTHENTICATION keys.
    fn refused_credit_keys(purpose: Purpose) -> Vec<(&'static str, IdentityPublicKey)> {
        let mut eddsa = key(1, purpose);
        eddsa.set_key_type(KeyType::EDDSA_25519_HASH160);
        vec![
            ("expired", key(1, purpose).with_limits(None, Some(1))),
            ("EdDSA", eddsa),
        ]
    }

    /// Regression: the automatic transfer and withdrawal choices checked only
    /// purpose, disabled state and the private half, so a key Platform
    /// refuses won over a later usable key and the send failed.
    #[test]
    fn automatic_credit_keys_skip_a_key_platform_refuses() {
        for (case, refused) in refused_credit_keys(Purpose::TRANSFER) {
            let usable = key(2, Purpose::TRANSFER);
            let qi = build_identity(
                IdentityType::User,
                vec![refused.clone(), usable.clone()],
                vec![refused, usable],
            );
            assert_eq!(qi.resolve_transfer_signing_key(None), Ok(2), "{case}");
            assert_eq!(qi.transfer_signing_key().map(|k| k.id()), Some(2), "{case}");
            assert_eq!(qi.resolve_withdrawal_signing_key(None), Ok(2), "{case}");
            assert_eq!(
                qi.withdrawal_signing_key().map(|k| k.id()),
                Some(2),
                "{case}"
            );
        }
    }

    /// A masternode whose TRANSFER key Platform refuses withdraws with its
    /// OWNER key instead.
    #[test]
    fn a_masternode_withdrawal_falls_back_to_owner_past_a_refused_transfer_key() {
        for (case, refused) in refused_credit_keys(Purpose::TRANSFER) {
            let owner = key(2, Purpose::OWNER);
            let qi = build_identity(
                IdentityType::Masternode,
                vec![refused.clone(), owner.clone()],
                vec![refused, owner],
            );
            assert_eq!(qi.resolve_withdrawal_signing_key(None), Ok(2), "{case}");
        }
    }

    /// A user identity never withdraws with an OWNER key, as before.
    #[test]
    fn a_user_withdrawal_never_takes_an_owner_key() {
        let owner = key(1, Purpose::OWNER);
        let qi = build_identity(IdentityType::User, vec![owner.clone()], vec![owner]);
        assert!(qi.withdrawal_signing_key().is_none());
        assert_eq!(qi.withdrawal_key_status(), SigningKeyStatus::NoneHeld);
    }

    /// The transfer and withdrawal gates open exactly when the automatic
    /// choice picks a key, and tell a held-but-unusable key apart from none.
    #[test]
    fn the_credit_key_gates_open_exactly_when_a_key_is_picked() {
        for (case, refused) in refused_credit_keys(Purpose::TRANSFER) {
            let qi = build_identity(IdentityType::User, vec![refused.clone()], vec![refused]);
            assert_eq!(
                qi.transfer_key_status(),
                SigningKeyStatus::HeldButUnusable,
                "{case}"
            );
            assert_eq!(
                qi.withdrawal_key_status(),
                SigningKeyStatus::HeldButUnusable,
                "{case}"
            );
            assert!(!qi.can_attempt_withdrawal(UserRole::Developer), "{case}");
        }

        let public_only =
            build_identity(IdentityType::User, vec![key(1, Purpose::TRANSFER)], vec![]);
        assert_eq!(
            public_only.transfer_key_status(),
            SigningKeyStatus::NoneHeld
        );
        assert_eq!(
            public_only.withdrawal_key_status(),
            SigningKeyStatus::NoneHeld
        );

        let usable = key(1, Purpose::TRANSFER);
        let qi = build_identity(IdentityType::User, vec![usable.clone()], vec![usable]);
        assert_eq!(qi.transfer_key_status(), SigningKeyStatus::Usable);
        assert_eq!(qi.withdrawal_key_status(), SigningKeyStatus::Usable);
        assert!(qi.can_attempt_withdrawal(UserRole::Everyday));
    }

    fn payout_key(id: KeyID, hash: [u8; 20]) -> IdentityPublicKey {
        let mut k = key(id, Purpose::TRANSFER);
        k.set_key_type(KeyType::ECDSA_HASH160);
        k.set_data(BinaryData::new(hash.to_vec()));
        k
    }

    fn addr(hash: [u8; 20]) -> Address {
        Address::new(
            Network::Testnet,
            Payload::PubkeyHash(PubkeyHash::from_byte_array(hash)),
        )
    }

    /// Repro for the owner-key withdrawal bug: Platform rejects an owner-key
    /// withdrawal that carries an output script. When only the OWNER key is
    /// loaded and the user targets the registered payout address, the output
    /// script must be omitted so Platform routes to the payout address.
    #[test]
    fn owner_key_withdrawal_to_payout_omits_output_script() {
        let owner = key(1, Purpose::OWNER);
        let payout = payout_key(2, [0x11; 20]);
        let qi = build_identity(
            IdentityType::Masternode,
            vec![owner.clone(), payout],
            vec![owner],
        );
        let payout_addr = qi
            .masternode_payout_address(Network::Testnet)
            .expect("payout address");

        assert_eq!(
            qi.resolve_withdrawal_output(
                Some(Purpose::OWNER),
                Some(payout_addr),
                Network::Testnet,
            ),
            Ok(None),
        );
        assert_eq!(
            qi.resolve_withdrawal_output(Some(Purpose::OWNER), None, Network::Testnet),
            Ok(None),
        );
    }

    #[test]
    fn owner_key_withdrawal_to_other_address_is_rejected() {
        let owner = key(1, Purpose::OWNER);
        let payout = payout_key(2, [0x11; 20]);
        let qi = build_identity(
            IdentityType::Masternode,
            vec![owner.clone(), payout],
            vec![owner],
        );
        assert_eq!(
            qi.resolve_withdrawal_output(
                Some(Purpose::OWNER),
                Some(addr([0x22; 20])),
                Network::Testnet,
            ),
            Err(OwnerKeyWithdrawalNotAllowed),
        );
    }

    #[test]
    fn transfer_key_withdrawal_passes_requested_address_through() {
        let transfer = payout_key(2, [0x11; 20]);
        let qi = build_identity(
            IdentityType::Masternode,
            vec![transfer.clone()],
            vec![transfer],
        );
        let requested = addr([0x22; 20]);
        assert_eq!(
            qi.resolve_withdrawal_output(
                Some(Purpose::TRANSFER),
                Some(requested.clone()),
                Network::Testnet,
            ),
            Ok(Some(requested)),
        );
    }
}

/// Regression coverage for the `from_bytes` decode-limit fix (PR #885): a
/// corrupted or length-inflated blob must decode to a graceful `Err`, never
/// abort the process.
///
/// This deliberately does NOT decode a full `QualifiedIdentity` blob. Crafting
/// a byte-exact corruption of a real encoded identity is fragile — it would
/// tie the test to the current field order of a struct with many nested
/// types, and it does not need to succeed through `Identity`'s own encoding
/// to prove the point. `from_bytes`'s vulnerability lived entirely in its
/// bincode *configuration*, not in `QualifiedIdentity`'s shape: any
/// length-prefixed collection decoded under that configuration was exposed.
/// Exercising the exact same configuration directly against a minimal,
/// hand-built length-inflated prefix pins the actual fix (the config change)
/// precisely, and stays valid regardless of future changes to
/// `QualifiedIdentity`'s fields.
///
/// The prefix construction mirrors the live reproduction from the review: a
/// `u64` varint length header (bincode's `U64_BYTE` marker, 253) claiming an
/// enormous element count, followed by only a couple of trailing bytes --
/// exactly what a single flipped continuation bit or a truncated file
/// produces on a real blob. Before the fix (decoding under
/// `bincode::config::standard()`, i.e. `NoLimit`), decoding this buffer as
/// `Vec<u8>` pre-allocates the claimed length and aborts the process --
/// confirmed by a standalone probe run outside the test harness during
/// review, since an in-process abort cannot be asserted as a normal test
/// failure (it takes the whole test binary down with it). After the fix
/// (decoding under `IDENTITY_BLOB_DECODE_LIMIT`), the same buffer must return
/// `DecodeError::LimitExceeded` instead.
#[cfg(test)]
mod decode_limit_tests {
    use super::identity_blob_decode_config;

    #[test]
    fn a_length_inflated_collection_prefix_is_rejected_not_preallocated() {
        // bincode 2.0.1's varint scheme: 253 (`U64_BYTE`) marks "the next 8
        // bytes are a little-endian u64 length". Claim far more than the
        // configured limit, then supply only 2 trailing bytes -- ordinary
        // bit-flip/truncation corruption never has the claimed payload
        // actually present.
        const U64_VARINT_MARKER: u8 = 253;
        let claimed_len: u64 = 1 << 40; // 1 TiB -- larger than any real identity blob
        let mut corrupted = vec![U64_VARINT_MARKER];
        corrupted.extend_from_slice(&claimed_len.to_le_bytes());
        corrupted.extend_from_slice(&[0xAA, 0xBB]);

        // Uses the SAME config function `from_bytes` calls -- not a second
        // hand-typed `.with_limit()` -- so a regression in that shared
        // function is what this test actually catches.
        let result: Result<(Vec<u8>, usize), bincode::error::DecodeError> =
            bincode::decode_from_slice(&corrupted, identity_blob_decode_config());

        match result {
            Err(bincode::error::DecodeError::LimitExceeded) => {}
            other => panic!(
                "expected DecodeError::LimitExceeded for a length-inflated prefix, got \
                 {other:?} -- if from_bytes's decode config regresses to NoLimit this \
                 same buffer would instead pre-allocate 1 TiB and abort the process"
            ),
        }
    }

    /// Sanity check that the limit is not so tight it rejects ordinary
    /// legitimate data -- a real `QualifiedIdentity` with keys is far under
    /// 16 MiB (the golden v0.9.3 fixture blob decoded elsewhere in this crate
    /// is a few hundred bytes), so a plain in-bounds `Vec<u8>` must still
    /// round-trip under the same limited config.
    #[test]
    fn an_ordinary_small_payload_still_decodes_under_the_limit() {
        let payload = vec![0xABu8; 4096];
        let encoded = bincode::encode_to_vec(&payload, identity_blob_decode_config())
            .expect("encode under the limit");
        let (decoded, _): (Vec<u8>, usize) =
            bincode::decode_from_slice(&encoded, identity_blob_decode_config())
                .expect("decode under the limit");
        assert_eq!(decoded, payload);
    }
}

/// Protocol version 14 added `IdentityPublicKey::V1` (key limits) and
/// `ContractBounds::ContractGroup`. Stored identity blobs carry both enums, so
/// blobs written before the bump must decode unchanged and the new variants
/// must round-trip.
#[cfg(test)]
mod protocol_v14_compat_tests {
    use super::*;

    use crate::model::identity_key_usability::SigningScope;
    use dash_sdk::dpp::data_contract::document_type::DocumentTypeRef;
    use dash_sdk::dpp::data_contract::document_type::accessors::DocumentTypeV0Getters;
    use dash_sdk::dpp::identity::accessors::IdentitySettersV0;
    use dash_sdk::dpp::identity::identity_public_key::accessors::v1::IdentityPublicKeyGettersV1;
    use dash_sdk::dpp::identity::identity_public_key::contract_bounds::ContractBounds;
    use dash_sdk::dpp::version::PlatformVersion;
    use dash_sdk::platform::Identifier;

    /// Upstream platform-wallet's `usable_authentication_key` is the reference
    /// order: unlimited keys precede limited keys, then the weakest qualifying
    /// level precedes stronger levels for keys of the same type. A delegated (budgeted) HIGH key is not
    /// spent while an unlimited CRITICAL key is held.
    #[test]
    fn a_document_action_prefers_an_unlimited_key_at_any_accepted_level() {
        use crate::context::test_support::{auth_key, dashpay_contract, identity_holding};
        let contract = dashpay_contract();
        let identity = identity_holding(&[
            auth_key(1, SecurityLevel::CRITICAL),
            auth_key(2, SecurityLevel::HIGH).with_limits(Some(5_000), None),
        ]);
        assert_eq!(
            identity
                .dashpay_signing_key(&contract, "contactRequest")
                .map(|key| key.id()),
            Some(1),
            "the unlimited CRITICAL key, not the budgeted HIGH key"
        );

        let identity = identity_holding(&[
            auth_key(1, SecurityLevel::CRITICAL),
            auth_key(2, SecurityLevel::HIGH),
        ]);
        assert_eq!(
            identity
                .dashpay_signing_key(&contract, "contactRequest")
                .map(|key| key.id()),
            Some(2),
            "the weakest qualifying unlimited key preserves stronger keys"
        );
    }

    /// Regression: the automatic choice took any key with a private half
    /// filed, so an unlimited key filed under a wallet this device does not
    /// hold, or in the legacy encrypted form, won over a usable limited key,
    /// and signing then failed instead of falling back to the usable key.
    #[test]
    fn automatic_choice_skips_a_key_whose_private_half_cannot_be_obtained() {
        use crate::context::test_support::{auth_key, dashpay_contract, identity_holding};
        use crate::model::qualified_identity::encrypted_key_storage::{
            PrivateKeyData, WalletDerivationPath,
        };
        let unlimited = auth_key(1, SecurityLevel::HIGH);
        let limited = auth_key(2, SecurityLevel::HIGH).with_limits(Some(5_000), None);
        for unobtainable in [
            PrivateKeyData::AtWalletDerivationPath(WalletDerivationPath {
                wallet_seed_hash: [0x7D; 32],
                derivation_path: Default::default(),
            }),
            PrivateKeyData::Encrypted(vec![0; 48]),
        ] {
            let mut identity = identity_holding(&[unlimited.clone(), limited.clone()]);
            identity.private_keys.insert_at(
                (PrivateKeyTarget::PrivateKeyOnMainIdentity, 1),
                (unlimited.clone().into(), unobtainable.clone()),
            );
            assert_eq!(
                identity
                    .dashpay_signing_key(&dashpay_contract(), "contactRequest")
                    .map(|key| key.id()),
                Some(2),
                "{unobtainable:?}"
            );
        }
    }

    /// A document requirement cannot widen the batch signature levels:
    /// BatchTransitionV1 accepts CRITICAL, HIGH and MEDIUM, never MASTER.
    #[test]
    fn a_master_document_requirement_cannot_override_batch_signature_levels() {
        use crate::context::test_support::{auth_key, identity_holding};
        use dash_sdk::dpp::data_contract::config::DataContractConfig;
        use dash_sdk::dpp::data_contract::document_type::DocumentType;
        use dash_sdk::dpp::platform_value::platform_value;

        let version = PlatformVersion::get(14).expect("protocol 14");
        let config = DataContractConfig::default_for_version(version).expect("config");
        let document_type = DocumentType::try_from_schema(
            Identifier::new([1; 32]),
            1,
            config.version(),
            "vault",
            platform_value!({
                "type": "object",
                "signatureSecurityLevelRequirement": 0_u32,
                "properties": {"value": {"type": "string", "maxLength": 20_u32, "position": 0_u32}},
                "additionalProperties": false,
            }),
            None,
            &BTreeMap::new(),
            &config,
            false,
            &mut Vec::new(),
            version,
        )
        .expect("a document type requiring MASTER");
        let identity = identity_holding(&[
            auth_key(1, SecurityLevel::CRITICAL),
            auth_key(2, SecurityLevel::MASTER),
        ]);
        assert_eq!(
            identity
                .document_signing_key(
                    SigningScope::Document {
                        contract_id: Identifier::new([1; 32]),
                        document_type_name: "vault",
                    },
                    &document_type.as_ref(),
                    PLATFORM_SIGNING_KEY_TYPES,
                )
                .map(|key| key.id()),
            None
        );
    }

    /// Regression: the contactRequest and contactInfo key choices admitted
    /// MEDIUM keys, which the document types refuse, so an unlimited MEDIUM
    /// key beat a held limited HIGH key and the write was refused.
    #[test]
    fn a_dashpay_document_is_signed_with_a_key_its_document_type_accepts() {
        use crate::context::test_support::{auth_key, dashpay_contract, identity_holding};
        let limited_high = auth_key(1, SecurityLevel::HIGH).with_limits(Some(5_000), None);
        let identity = identity_holding(&[limited_high, auth_key(2, SecurityLevel::MEDIUM)]);
        for name in ["contactRequest", "contactInfo"] {
            assert_eq!(
                identity
                    .dashpay_signing_key(&dashpay_contract(), name)
                    .map(|key| key.id()),
                Some(1),
                "{name}"
            );
        }
    }

    /// DashPay documents are signed with an ECDSA key, as upstream
    /// platform-wallet's DashPay writes require; a BLS or EdDSA key is
    /// skipped even at an accepted level.
    #[test]
    fn a_dashpay_document_is_signed_with_an_ecdsa_key() {
        use crate::context::test_support::{auth_key, dashpay_contract, identity_holding};
        use dash_sdk::dpp::identity::identity_public_key::v0::IdentityPublicKeyV0;

        let typed = |id: KeyID, key_type: KeyType, len: usize| -> IdentityPublicKey {
            IdentityPublicKeyV0 {
                id,
                purpose: Purpose::AUTHENTICATION,
                security_level: SecurityLevel::HIGH,
                contract_bounds: None,
                key_type,
                read_only: false,
                data: vec![2; len].into(),
                disabled_at: None,
            }
            .into()
        };
        let contract = dashpay_contract();
        let identity = identity_holding(&[
            typed(1, KeyType::BLS12_381, 48),
            typed(2, KeyType::EDDSA_25519_HASH160, 20),
            auth_key(3, SecurityLevel::HIGH),
        ]);
        for name in ["contactRequest", "contactInfo"] {
            assert_eq!(
                identity
                    .dashpay_signing_key(&contract, name)
                    .map(|key| key.id()),
                Some(3),
                "{name}"
            );
        }

        let identity = identity_holding(&[typed(1, KeyType::ECDSA_HASH160, 20)]);
        assert_eq!(
            identity
                .dashpay_signing_key(&contract, "contactRequest")
                .map(|key| key.id()),
            Some(1),
            "an ECDSA_HASH160 key signs like an ECDSA_SECP256K1 key"
        );
    }

    /// The bundled v0.9.3 profile: real identity rows written by DET v0.9.3.
    const V0_9_3_DATA_SQL: &str =
        include_str!("../../../tests/migration-fixtures/v0.9.3-public-identities/data.sql");

    /// The stored blob of the v0.9.3 user identity `public-dpns-user`.
    fn v0_9_3_user_blob() -> Vec<u8> {
        const ROW: &str = "INSERT INTO \"identity\" VALUES(X'3B9DA97EBC06C07C0C0C48695EA5D36CAECE9E19E4944AAE5548691D9A80FAE5',X'";
        let start = V0_9_3_DATA_SQL.find(ROW).expect("the user identity row") + ROW.len();
        let len = V0_9_3_DATA_SQL[start..]
            .find('\'')
            .expect("the end of the blob literal");
        hex::decode(&V0_9_3_DATA_SQL[start..start + len]).expect("a hex blob")
    }

    #[test]
    fn a_blob_written_before_protocol_v14_still_decodes_with_v0_keys() {
        let qi = QualifiedIdentity::from_bytes(&v0_9_3_user_blob()).expect("decodes");

        let keys = qi.identity.public_keys();
        assert_eq!(keys.len(), 6, "as the v0.9.3 fixture expectations list");
        assert!(
            keys.values().all(|k| matches!(k, IdentityPublicKey::V0(_))),
            "every pre-v14 key decodes as V0"
        );
        assert!(keys.values().all(|k| !k.has_limits()));
        let bounds: Vec<_> = keys.values().filter_map(|k| k.contract_bounds()).collect();
        assert_eq!(
            bounds.len(),
            2,
            "the DashPay encryption and decryption keys"
        );
        assert!(bounds.iter().all(|b| matches!(
            b,
            ContractBounds::SingleContractDocumentType { document_type_name, .. }
                if document_type_name == "contactRequest"
        )));

        let reencoded = QualifiedIdentity::from_bytes(&qi.to_bytes()).expect("re-decodes");
        assert_eq!(reencoded.identity, qi.identity, "a re-save keeps every key");
    }

    #[test]
    fn keys_with_limits_and_group_bounds_round_trip_through_the_blob() {
        let mut qi = QualifiedIdentity::from_bytes(&v0_9_3_user_blob()).expect("decodes");
        let pv = PlatformVersion::latest();
        let limited = IdentityPublicKey::random_key(10, Some(1), pv)
            .with_limits(Some(5_000_000), Some(1_900_000_000_000));
        let grouped = match IdentityPublicKey::random_key(11, Some(2), pv) {
            IdentityPublicKey::V0(mut v0) => {
                v0.contract_bounds = Some(ContractBounds::ContractGroup {
                    id: Identifier::from([7u8; 32]),
                });
                IdentityPublicKey::V0(v0)
            }
            other => other,
        };
        let mut keys = qi.identity.public_keys().clone();
        keys.insert(10, limited.clone());
        keys.insert(11, grouped.clone());
        qi.identity.set_public_keys(keys);

        let decoded = QualifiedIdentity::from_bytes(&qi.to_bytes()).expect("decodes");
        let keys = decoded.identity.public_keys();
        assert_eq!(keys.get(&10), Some(&limited));
        assert_eq!(keys[&10].total_budget(), Some(5_000_000));
        assert_eq!(keys[&10].expires_at(), Some(1_900_000_000_000));
        assert_eq!(keys.get(&11), Some(&grouped));
    }

    /// A key extended on the network but stored here as its expired copy is
    /// judged by the live key: no "expired" caveat (the key chooser's view).
    #[test]
    fn an_extended_key_is_not_reported_expired_from_its_stale_copy() {
        use crate::model::identity_key_usability::{KeyCaveat, key_caveats};
        let pv = PlatformVersion::latest();
        let stale = IdentityPublicKey::random_key(7, Some(7), pv).with_limits(None, Some(1));
        let extended = stale.clone().with_limits(None, Some(u64::MAX));
        let mut qi = QualifiedIdentity::from_bytes(&v0_9_3_user_blob()).expect("decodes");
        qi.identity
            .set_public_keys(BTreeMap::from([(7, extended.clone())]));

        let live = qi.live_public_key(&stale);
        assert_eq!(live, &extended);
        let caveats = key_caveats(live, SigningScope::NonBatch, 1_000);
        assert!(
            !caveats
                .iter()
                .any(|caveat| matches!(caveat, KeyCaveat::Expired { .. })),
            "{caveats:?}"
        );
        assert!(
            key_caveats(&stale, SigningScope::NonBatch, 1_000)
                .iter()
                .any(|caveat| matches!(caveat, KeyCaveat::Expired { .. })),
            "the stale copy alone would say expired"
        );
    }

    /// Platform accepts a stronger key than a document type requires, so a
    /// CRITICAL key signs a HIGH document type when no HIGH key is held; a
    /// MASTER key never does.
    #[test]
    fn document_signing_key_accepts_a_stronger_key_than_required() {
        use crate::context::test_support::{auth_key, identity_holding};
        use dash_sdk::dpp::data_contract::accessors::v0::DataContractV0Getters;

        let pv = PlatformVersion::latest();
        let dpns = dash_sdk::dpp::system_data_contracts::load_system_data_contract(
            dash_sdk::dpp::system_data_contracts::SystemDataContract::DPNS,
            pv,
        )
        .expect("the DPNS contract");
        let preorder: DocumentTypeRef = dpns.document_type_for_name("preorder").expect("preorder");
        assert_eq!(preorder.security_level_requirement(), SecurityLevel::HIGH);

        let qi = identity_holding(&[
            auth_key(1, SecurityLevel::MASTER),
            auth_key(2, SecurityLevel::CRITICAL),
        ]);
        let scope = SigningScope::ContractWide {
            contract_id: dpns.id(),
        };
        assert_eq!(
            qi.document_signing_key(scope, &preorder, DPNS_SIGNING_KEY_TYPES)
                .map(|k| k.id()),
            Some(2),
            "the CRITICAL key, never the MASTER key"
        );

        // DIP-11 prefers the weakest qualifying key before key id.
        let qi = identity_holding(&[
            auth_key(1, SecurityLevel::MASTER),
            auth_key(2, SecurityLevel::CRITICAL),
            auth_key(3, SecurityLevel::HIGH),
        ]);
        assert_eq!(
            qi.document_signing_key(scope, &preorder, DPNS_SIGNING_KEY_TYPES)
                .map(|k| k.id()),
            Some(3),
            "the HIGH key signs before the stronger CRITICAL key"
        );
    }

    /// Regression: a token transfer took only a CRITICAL AUTHENTICATION key,
    /// so an identity holding only a CRITICAL TRANSFER key, which DPP also
    /// accepts for a batch of one token transfer or claim, could not send.
    #[test]
    fn a_single_token_transition_falls_back_to_a_transfer_key() {
        use crate::context::test_support::{auth_key, identity_holding};
        use dash_sdk::dpp::identity::identity_public_key::accessors::v0::IdentityPublicKeySettersV0;

        let contract_id = Identifier::new([0x70; 32]);
        let transfer = |id: KeyID, level| {
            let mut key = auth_key(id, level);
            key.set_purpose(Purpose::TRANSFER);
            key
        };

        let qi = identity_holding(&[transfer(1, SecurityLevel::CRITICAL)]);
        assert_eq!(
            qi.single_token_transition_key(contract_id).map(|k| k.id()),
            Some(1)
        );
        assert!(qi.holds_single_token_transition_key());

        let qi = identity_holding(&[
            transfer(1, SecurityLevel::CRITICAL),
            auth_key(2, SecurityLevel::CRITICAL),
        ]);
        assert_eq!(
            qi.single_token_transition_key(contract_id).map(|k| k.id()),
            Some(2),
            "an authentication key first"
        );

        let qi = identity_holding(&[
            transfer(1, SecurityLevel::HIGH),
            auth_key(2, SecurityLevel::HIGH),
        ]);
        assert!(qi.single_token_transition_key(contract_id).is_none());
        assert!(!qi.holds_single_token_transition_key());
    }

    #[test]
    fn single_token_transition_prefers_unlimited_keys_across_purposes() {
        use crate::context::test_support::{auth_key, identity_holding};
        use dash_sdk::dpp::identity::identity_public_key::accessors::v0::IdentityPublicKeySettersV0;

        let contract_id = Identifier::new([0x70; 32]);
        for (auth_limited, transfer_limited, expected) in [
            (true, false, 2),
            (false, true, 1),
            (false, false, 1),
            (true, true, 1),
        ] {
            let mut auth = auth_key(1, SecurityLevel::CRITICAL);
            let mut transfer = auth_key(2, SecurityLevel::CRITICAL);
            transfer.set_purpose(Purpose::TRANSFER);
            if auth_limited {
                auth = auth.with_limits(Some(1_000), None);
            }
            if transfer_limited {
                transfer = transfer.with_limits(Some(1_000), None);
            }
            let identity = identity_holding(&[auth, transfer]);
            assert_eq!(
                identity
                    .single_token_transition_key(contract_id)
                    .map(|key| key.id()),
                Some(expected),
                "unlimited keys precede limited keys across both purposes"
            );
        }
    }

    /// Regression: the single token transition key took any key type, so a
    /// CRITICAL EdDSA authentication key, which Platform refuses, shadowed a
    /// usable CRITICAL TRANSFER key, and the gate counted it as usable.
    #[test]
    fn a_single_token_transition_skips_a_key_platform_cannot_verify() {
        use crate::context::test_support::{auth_key, identity_holding};
        use dash_sdk::dpp::identity::identity_public_key::accessors::v0::IdentityPublicKeySettersV0;

        let mut eddsa = auth_key(1, SecurityLevel::CRITICAL);
        eddsa.set_key_type(KeyType::EDDSA_25519_HASH160);
        let mut transfer = auth_key(2, SecurityLevel::CRITICAL);
        transfer.set_purpose(Purpose::TRANSFER);

        let qi = identity_holding(&[eddsa.clone(), transfer]);
        assert_eq!(
            qi.single_token_transition_key(Identifier::new([0x70; 32]))
                .map(|k| k.id()),
            Some(2)
        );
        assert!(!identity_holding(&[eddsa]).holds_single_token_transition_key());

        let mut bls = auth_key(3, SecurityLevel::CRITICAL);
        bls.set_key_type(KeyType::BLS12_381);
        assert!(
            identity_holding(&[bls]).holds_single_token_transition_key(),
            "Platform verifies BLS signatures"
        );
    }

    /// Regression: the token transfer and claim gate counted any filed
    /// CRITICAL key, while the transition signs only with a live key valid
    /// for the contract whose private half this device can read, so an
    /// identity holding only an expired, elsewhere-bound or unreadable key got
    /// a form it could not send. The gate opens exactly when the key choice
    /// picks a key.
    #[test]
    fn the_single_token_gate_opens_exactly_when_a_key_is_picked() {
        use crate::context::test_support::{auth_key, bound_to, identity_holding};
        use crate::model::qualified_identity::encrypted_key_storage::PrivateKeyData;
        use crate::model::qualified_identity::qualified_identity_public_key::QualifiedIdentityPublicKey;

        let contract_id = Identifier::new([0x70; 32]);
        let critical = |id| auth_key(id, SecurityLevel::CRITICAL);
        let expired = identity_holding(&[critical(1).with_limits(None, Some(1))]);
        let elsewhere = identity_holding(&[bound_to(
            critical(1),
            ContractBounds::SingleContract {
                id: Identifier::new([0x09; 32]),
            },
        )]);
        let mut unreadable = identity_holding(&[critical(1)]);
        unreadable.private_keys.insert_at(
            (PrivateKeyTarget::PrivateKeyOnMainIdentity, 1),
            (
                QualifiedIdentityPublicKey {
                    identity_public_key: critical(1),
                    in_wallet_at_derivation_path: None,
                },
                PrivateKeyData::Encrypted(vec![1; 48]),
            ),
        );
        for (case, qi) in [
            ("expired", &expired),
            ("bound elsewhere", &elsewhere),
            ("not readable here", &unreadable),
        ] {
            assert!(
                qi.single_token_transition_key(contract_id).is_none(),
                "{case}"
            );
            assert_eq!(
                qi.single_token_transition_key_status(contract_id),
                SigningKeyStatus::HeldButUnusable,
                "{case}"
            );
        }

        let bound_here = identity_holding(&[bound_to(
            critical(1),
            ContractBounds::SingleContract { id: contract_id },
        )]);
        assert!(
            bound_here
                .single_token_transition_key(contract_id)
                .is_some()
        );
        assert_eq!(
            bound_here.single_token_transition_key_status(contract_id),
            SigningKeyStatus::Usable
        );
        assert_eq!(
            identity_holding(&[auth_key(1, SecurityLevel::HIGH)])
                .single_token_transition_key_status(contract_id),
            SigningKeyStatus::NoneHeld
        );
    }

    /// Regression: the generic token action forms (mint, burn, pricing,
    /// purchase, configuration…) opened whenever a CRITICAL AUTHENTICATION key
    /// was filed, while the action signs only with a live key valid for the
    /// token's contract whose private half this device can obtain. The gate
    /// opens exactly when the action's key choice picks a key.
    #[test]
    fn the_token_action_gate_opens_exactly_when_a_key_is_picked() {
        use crate::context::test_support::{
            auth_key, bound_to, hold_as_legacy_encrypted, hold_as_wallet_reference,
            identity_holding,
        };
        use dash_sdk::dpp::identity::identity_public_key::accessors::v0::IdentityPublicKeySettersV0;

        let contract_id = Identifier::new([0x70; 32]);
        let critical = |id| auth_key(id, SecurityLevel::CRITICAL);
        let expired = identity_holding(&[critical(1).with_limits(None, Some(1))]);
        let elsewhere = identity_holding(&[bound_to(
            critical(1),
            ContractBounds::SingleContract {
                id: Identifier::new([0x09; 32]),
            },
        )]);
        let mut legacy = identity_holding(&[critical(1)]);
        hold_as_legacy_encrypted(&mut legacy, 1);
        let mut walletless = identity_holding(&[critical(1)]);
        hold_as_wallet_reference(&mut walletless, 1, [0x5A; 32]);
        let mut transfer_only = critical(1);
        transfer_only.set_purpose(Purpose::TRANSFER);
        let transfer_only = identity_holding(&[transfer_only]);

        for (case, qi) in [
            ("expired", &expired),
            ("bound elsewhere", &elsewhere),
            ("legacy encrypted", &legacy),
            ("wallet not here", &walletless),
        ] {
            assert!(qi.token_action_key(contract_id).is_none(), "{case}");
            assert_eq!(
                qi.token_action_key_status(contract_id),
                SigningKeyStatus::HeldButUnusable,
                "{case}"
            );
        }

        let bound_here = identity_holding(&[bound_to(
            critical(1),
            ContractBounds::SingleContract { id: contract_id },
        )]);
        assert!(bound_here.token_action_key(contract_id).is_some());
        assert_eq!(
            bound_here.token_action_key_status(contract_id),
            SigningKeyStatus::Usable
        );
        for (case, qi) in [
            (
                "a HIGH key",
                identity_holding(&[auth_key(1, SecurityLevel::HIGH)]),
            ),
            ("a transfer key", transfer_only),
        ] {
            assert_eq!(
                qi.token_action_key_status(contract_id),
                SigningKeyStatus::NoneHeld,
                "{case}: a token action signs only with an authentication key"
            );
        }
    }

    /// Regression: an identity update signed with the first filed MASTER key,
    /// so after a master rotation the disabled predecessor shadowed its
    /// usable replacement and Platform refused the update.
    #[test]
    fn an_identity_update_signs_with_the_live_master_key() {
        use crate::context::test_support::{auth_key, identity_holding};
        use dash_sdk::dpp::identity::identity_public_key::accessors::v0::IdentityPublicKeySettersV0;
        let mut predecessor = auth_key(0, SecurityLevel::MASTER);
        predecessor.set_disabled_at(1);
        let qi = identity_holding(&[predecessor, auth_key(1, SecurityLevel::MASTER)]);
        assert_eq!(
            qi.identity_update_signing_key().map(|key| key.id()),
            Some(1)
        );

        let mut node = qi.clone();
        node.identity_type = IdentityType::Masternode;
        assert!(node.identity_update_signing_key().is_none());
    }

    /// An authentication key bound to a contract group, which only Platform
    /// can match to the token's contract, is never picked automatically, and the
    /// token gates then closed before the Advanced chooser that offers it.
    /// Such a key leaves the choice to the user; an expired one does not.
    #[test]
    fn a_contract_group_key_leaves_the_token_key_to_the_user() {
        use crate::context::test_support::{auth_key, bound_to, identity_holding};
        use dash_sdk::dpp::identity::identity_public_key::accessors::v0::IdentityPublicKeySettersV0;

        let contract_id = Identifier::new([0x70; 32]);
        let group = |key| {
            bound_to(
                key,
                ContractBounds::ContractGroup {
                    id: Identifier::new([0x6A; 32]),
                },
            )
        };
        let auth = group(auth_key(1, SecurityLevel::CRITICAL));
        let mut transfer = auth.clone();
        transfer.set_purpose(Purpose::TRANSFER);

        let qi = identity_holding(std::slice::from_ref(&auth));
        assert!(qi.token_action_key(contract_id).is_none());
        assert_eq!(
            qi.token_action_key_status(contract_id),
            SigningKeyStatus::ManualChoiceOnly
        );
        for (case, key, expected) in [
            ("authentication", auth, SigningKeyStatus::ManualChoiceOnly),
            ("transfer", transfer, SigningKeyStatus::Usable),
        ] {
            let qi = identity_holding(std::slice::from_ref(&key));
            // Contract bounds constrain only authentication keys in consensus.
            assert_eq!(
                qi.single_token_transition_key(contract_id).is_some(),
                expected == SigningKeyStatus::Usable
            );
            assert_eq!(
                qi.single_token_transition_key_status(contract_id),
                expected,
                "{case}"
            );
            let expired = identity_holding(&[key.with_limits(None, Some(1))]);
            assert_eq!(
                expired.single_token_transition_key_status(contract_id),
                SigningKeyStatus::HeldButUnusable,
                "{case}, expired"
            );
        }
    }

    /// A token form reads its gate status and its automatic key from one
    /// selection: the status is `Usable` exactly when a key is picked, and
    /// the key is the one the separate lookup picks.
    #[test]
    fn a_token_key_selection_agrees_with_its_status() {
        use crate::context::test_support::{auth_key, bound_to, identity_holding};

        let contract_id = Identifier::new([0x70; 32]);
        let critical = |id| auth_key(id, SecurityLevel::CRITICAL);
        for (case, qi, expected) in [
            (
                "usable",
                identity_holding(&[critical(1)]),
                SigningKeyStatus::Usable,
            ),
            (
                "group only",
                identity_holding(&[bound_to(
                    critical(1),
                    ContractBounds::ContractGroup {
                        id: Identifier::new([0x6A; 32]),
                    },
                )]),
                SigningKeyStatus::ManualChoiceOnly,
            ),
            (
                "expired",
                identity_holding(&[critical(1).with_limits(None, Some(1))]),
                SigningKeyStatus::HeldButUnusable,
            ),
            (
                "none",
                identity_holding(&[auth_key(1, SecurityLevel::HIGH)]),
                SigningKeyStatus::NoneHeld,
            ),
        ] {
            let action = qi.token_action_key_selection(contract_id);
            assert_eq!(action.status, expected, "{case}");
            assert_eq!(action.key, qi.token_action_key(contract_id), "{case}");
            assert_eq!(action.key.is_some(), expected == SigningKeyStatus::Usable);

            let single = qi.single_token_transition_key_selection(contract_id);
            assert_eq!(single.status, expected, "{case}");
            assert_eq!(
                single.key,
                qi.single_token_transition_key(contract_id),
                "{case}"
            );
            assert_eq!(single.key.is_some(), expected == SigningKeyStatus::Usable);
        }
    }

    /// Regression: the automatic username registration key was taken of any
    /// key type, so a BLS or EdDSA key with a lower id won over an ECDSA key.
    #[test]
    fn a_username_registration_key_is_an_ecdsa_key() {
        use crate::context::test_support::{auth_key, identity_holding};
        use dash_sdk::dpp::identity::identity_public_key::accessors::v0::IdentityPublicKeySettersV0;

        let dpns = dash_sdk::dpp::system_data_contracts::load_system_data_contract(
            dash_sdk::dpp::system_data_contracts::SystemDataContract::DPNS,
            PlatformVersion::latest(),
        )
        .expect("the DPNS contract");
        let typed = |id: KeyID, key_type: KeyType| {
            let mut key = auth_key(id, SecurityLevel::HIGH);
            key.set_key_type(key_type);
            key
        };
        let qi = identity_holding(&[
            typed(1, KeyType::BLS12_381),
            typed(2, KeyType::EDDSA_25519_HASH160),
            typed(3, KeyType::ECDSA_SECP256K1),
        ]);
        assert_eq!(qi.username_registration_key(&dpns).map(|k| k.id()), Some(3));

        let qi = identity_holding(&[typed(1, KeyType::BLS12_381)]);
        assert!(qi.username_registration_key(&dpns).is_none());
    }

    /// Regression: the automatic username registration key met only the
    /// `preorder` document's requirement, so when `domain` asked for a
    /// stronger key the registration signed the second document with a key
    /// Platform refuses. Both documents' requirement decides, whichever is
    /// stricter.
    #[test]
    fn a_username_registration_key_meets_both_registration_documents() {
        use crate::context::test_support::{auth_key, dpns_contract_requiring, identity_holding};
        use crate::model::dpns_usernames::{dpns_security_levels, dpns_signing_requirement};

        let qi = identity_holding(&[
            auth_key(1, SecurityLevel::HIGH),
            auth_key(2, SecurityLevel::CRITICAL),
        ]);
        for (preorder, domain) in [
            (SecurityLevel::HIGH, SecurityLevel::CRITICAL),
            (SecurityLevel::CRITICAL, SecurityLevel::HIGH),
        ] {
            let dpns = dpns_contract_requiring(preorder, domain);
            let case = format!("preorder {preorder:?}, domain {domain:?}");
            assert_eq!(
                qi.username_registration_key(&dpns).map(|k| k.id()),
                Some(2),
                "{case}"
            );
            assert_eq!(
                dpns_security_levels(dpns_signing_requirement(&dpns)),
                vec![SecurityLevel::CRITICAL],
                "{case}: the Advanced chooser offers the same levels"
            );
        }
    }

    /// The DPNS levels are the ones the explicit-key check accepts: CRITICAL
    /// up to the requirement, never MASTER.
    #[test]
    fn dpns_levels_match_the_explicit_key_check() {
        use crate::context::test_support::auth_key;
        use crate::model::dpns_usernames::{dpns_key_requirements, dpns_security_levels};

        for required in SecurityLevel::full_range() {
            let levels = dpns_security_levels(required);
            for level in SecurityLevel::full_range() {
                assert_eq!(
                    levels.contains(&level),
                    dpns_key_requirements(&levels)
                        .check(&auth_key(1, level), &KeyLookupOnly)
                        .is_ok(),
                    "required {required:?}, key {level:?}"
                );
            }
        }
    }

    /// The document signing key skips a key Platform would refuse (expired,
    /// bound elsewhere) and prefers an unlimited key over a limited one.
    #[test]
    fn document_signing_key_picks_a_usable_unlimited_key() {
        use crate::context::test_support::{bound_to, identity_holding};
        use dash_sdk::dpp::data_contract::accessors::v0::DataContractV0Getters;

        let pv = PlatformVersion::latest();
        let dpns = dash_sdk::dpp::system_data_contracts::load_system_data_contract(
            dash_sdk::dpp::system_data_contracts::SystemDataContract::DPNS,
            pv,
        )
        .expect("the DPNS contract");
        let preorder: DocumentTypeRef = dpns.document_type_for_name("preorder").expect("preorder");
        let level = preorder.security_level_requirement();

        let auth_key = |id: KeyID| crate::context::test_support::auth_key(id, level);
        let expired = auth_key(1).with_limits(None, Some(1));
        let elsewhere = bound_to(
            auth_key(2),
            ContractBounds::SingleContract {
                id: Identifier::from([9u8; 32]),
            },
        );
        let limited = auth_key(3).with_limits(Some(1_000), None);
        let plain = auth_key(4);
        let mut qi = identity_holding(&[expired, elsewhere, limited, plain]);
        let scope = SigningScope::ContractWide {
            contract_id: dpns.id(),
        };
        assert_eq!(
            qi.document_signing_key(scope, &preorder, DPNS_SIGNING_KEY_TYPES)
                .map(|k| k.id()),
            Some(4),
            "the unlimited, unbound, live key"
        );

        let mut keys = qi.identity.public_keys().clone();
        keys.remove(&4);
        qi.identity.set_public_keys(keys);
        assert_eq!(
            qi.document_signing_key(scope, &preorder, DPNS_SIGNING_KEY_TYPES)
                .map(|k| k.id()),
            Some(3),
            "a limited key when it is the only usable one"
        );

        // The stored snapshot of key 3 is judged by the live key.
        let mut keys = qi.identity.public_keys().clone();
        let raised = keys[&3].clone().with_limits(Some(9_000), None);
        let snapshot = keys[&3].clone();
        keys.insert(3, raised.clone());
        qi.identity.set_public_keys(keys);
        assert_eq!(qi.live_public_key(&snapshot), &raised);
        let unknown = auth_key(42);
        assert_eq!(qi.live_public_key(&unknown), &unknown);

        // A held limited key beats an unlimited key whose private half is
        // not on this device.
        let mut keys = qi.identity.public_keys().clone();
        keys.insert(5, auth_key(5));
        qi.identity.set_public_keys(keys);
        assert_eq!(
            qi.document_signing_key(scope, &preorder, DPNS_SIGNING_KEY_TYPES)
                .map(|k| k.id()),
            Some(3),
            "the unlimited key 5 cannot be signed with here"
        );
    }
}
#[cfg(test)]
mod identity_display_name_tests {
    use super::*;
    use dash_sdk::dpp::version::PlatformVersion;
    use dash_sdk::platform::Identifier;

    fn identity() -> QualifiedIdentity {
        QualifiedIdentity {
            identity: Identity::new_with_id_and_keys(
                Identifier::from([42; 32]),
                BTreeMap::new(),
                PlatformVersion::latest(),
            )
            .expect("synthetic identity"),
            associated_voter_identity: None,
            associated_operator_identity: None,
            associated_owner_key_id: None,
            identity_type: IdentityType::User,
            alias: Some("Legacy local name".into()),
            private_keys: KeyStorage::default(),
            dpns_names: vec![],
            associated_wallets: BTreeMap::new(),
            secret_access: None,
            wallet_index: None,
            top_ups: BTreeMap::new(),
            status: IdentityStatus::Active,
            network: Network::Testnet,
        }
    }

    #[test]
    fn user_labels_ignore_legacy_local_name_and_use_username() {
        let mut identity = identity();
        identity.dpns_names.push(DPNSNameInfo {
            name: "alex.dash".into(),
            acquired_at: 0,
        });
        assert_eq!(
            identity.display_name_label(Some("Alex Profile")),
            "Alex Profile"
        );
        assert_eq!(identity.display_string(), "alex.dash");
        assert_eq!(identity.to_string(), "alex.dash");
    }

    #[test]
    fn user_labels_ignore_legacy_local_name_without_username() {
        let identity = identity();
        let id = identity.identity.id().to_string(Encoding::Base58);
        let expected = format!("{}…{}", &id[..5], &id[id.len() - 3..]);
        assert_eq!(identity.display_string(), expected);
        assert_eq!(identity.to_string(), expected);
    }

    #[test]
    fn node_administrative_name_is_preserved() {
        let mut identity = identity();
        identity.identity_type = IdentityType::Masternode;
        assert_eq!(identity.display_string(), "Legacy local name");
        assert_eq!(identity.to_string(), "Legacy local name");
    }

    #[test]
    fn node_alias_initialization_preserves_explicit_names_and_excludes_users() {
        for identity_type in [
            IdentityType::User,
            IdentityType::Masternode,
            IdentityType::Evonode,
        ] {
            for existing in [None, Some("Operator label"), Some("")] {
                let mut identity = identity();
                identity.identity_type = identity_type;
                identity.alias = existing.map(str::to_owned);
                identity.dpns_names = vec![DPNSNameInfo {
                    name: "first".into(),
                    acquired_at: 0,
                }];
                identity.initialize_node_alias(None, None);
                let expected = if identity_type == IdentityType::User {
                    existing
                } else {
                    existing.or(Some("first.dash"))
                };
                assert_eq!(
                    identity.alias.as_deref(),
                    expected,
                    "{identity_type:?}/{existing:?}"
                );
                identity.initialize_node_alias(Some("replacement"), Some("newly-registered"));
                assert_eq!(identity.alias.as_deref(), expected);
                assert_eq!(
                    identity.administrative_alias(),
                    if identity_type == IdentityType::User {
                        None
                    } else {
                        expected
                    }
                );
                if identity_type == IdentityType::User {
                    assert_eq!(identity.display_name_label(Some("Profile")), "Profile");
                }
            }
        }
    }

    #[test]
    fn node_alias_initialization_uses_explicit_then_dpns_names() {
        for identity_type in [
            IdentityType::User,
            IdentityType::Masternode,
            IdentityType::Evonode,
        ] {
            for (explicit, first_name, preferred, node_alias) in [
                (None, None, None, None),
                (None, Some("older"), None, Some("older.dash")),
                (None, None, Some("submitted"), Some("submitted.dash")),
                (
                    None,
                    Some("older"),
                    Some("submitted"),
                    Some("submitted.dash"),
                ),
                (Some(""), Some("older"), None, Some("older.dash")),
                (
                    Some(""),
                    Some("older"),
                    Some("submitted"),
                    Some("submitted.dash"),
                ),
                (
                    Some("Operator label"),
                    Some("older"),
                    Some("submitted"),
                    Some("Operator label"),
                ),
                (Some(" "), Some("older"), Some("submitted"), Some(" ")),
            ] {
                let mut identity = identity();
                identity.identity_type = identity_type;
                identity.alias = None;
                identity.dpns_names = first_name
                    .into_iter()
                    .map(|name| DPNSNameInfo {
                        name: name.into(),
                        acquired_at: 0,
                    })
                    .collect();
                identity.initialize_node_alias(explicit, preferred);
                let expected = if identity_type == IdentityType::User {
                    None
                } else {
                    node_alias
                };
                assert_eq!(
                    identity.alias.as_deref(),
                    expected,
                    "{identity_type:?}/{explicit:?}/{preferred:?}/{first_name:?}"
                );
            }
        }
    }

    #[test]
    fn legacy_local_name_round_trips_without_changing_identity_label() {
        let identity = identity();
        let bytes = bincode::encode_to_vec(&identity, bincode::config::standard()).unwrap();
        let (restored, consumed): (QualifiedIdentity, usize) =
            bincode::decode_from_slice(&bytes, bincode::config::standard()).unwrap();
        assert_eq!(consumed, bytes.len());
        assert_eq!(restored.alias, identity.alias);
        assert_eq!(restored.identity, identity.identity);
        assert_eq!(restored.private_keys, identity.private_keys);
        assert_ne!(restored.display_string(), "Legacy local name");
        assert_eq!(
            bincode::encode_to_vec(restored, bincode::config::standard()).unwrap(),
            bytes
        );
    }
}

#[cfg(test)]
mod top_up_index_tests {
    use super::withdrawal_key_tests::build_identity;
    use super::*;

    fn next_index_after(history: &[u32]) -> u32 {
        let mut identity = build_identity(IdentityType::User, vec![], vec![]);
        identity.top_ups = history.iter().map(|index| (*index, 1_000)).collect();
        identity.next_top_up_index()
    }

    #[test]
    fn the_first_top_up_takes_index_zero() {
        assert_eq!(next_index_after(&[]), 0);
    }

    #[test]
    fn a_top_up_follows_the_highest_stored_index() {
        assert_eq!(next_index_after(&[0, 1]), 2);
    }

    #[test]
    fn a_history_with_a_gap_does_not_reuse_a_stored_index() {
        assert_eq!(next_index_after(&[0, 2]), 3);
        assert_eq!(next_index_after(&[5]), 6);
    }

    #[test]
    fn a_history_holding_the_highest_index_falls_back_to_the_lowest_free_one() {
        assert_eq!(next_index_after(&[u32::MAX]), 0);
        assert_eq!(next_index_after(&[0, 1, u32::MAX]), 2);
    }
}
