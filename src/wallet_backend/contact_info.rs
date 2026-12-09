//! DashPay `contactInfo` (DIP-0015) through platform-wallet.
//!
//! platform-wallet fetches, matches, encodes and publishes `contactInfo`
//! documents itself; it asks the host only to seal and open their two
//! ciphertexts. [`ContactInfoCrypto`] answers those two calls with keys derived
//! up front, in one secret session per wallet. The child keys come from
//! platform-wallet's own `derive_contact_info_keys`, the AES steps from the
//! `platform-encryption` crate it uses, so both sides always agree.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use dash_sdk::dpp::ProtocolError;
use dash_sdk::dpp::address_funds::AddressWitness;
use dash_sdk::dpp::dashcore::Network;
use dash_sdk::dpp::dashcore::ecdsa::EcdsaSecretKey;
use dash_sdk::dpp::dashcore::signer as dashcore_signer;
use dash_sdk::dpp::identity::accessors::IdentityGettersV0;
use dash_sdk::dpp::identity::hash::IdentityPublicKeyHashMethodsV0;
use dash_sdk::dpp::identity::identity_public_key::accessors::v0::IdentityPublicKeyGettersV0;
use dash_sdk::dpp::identity::signer::Signer;
use dash_sdk::dpp::identity::{Identity, IdentityPublicKey, KeyType, Purpose, SecurityLevel};
use dash_sdk::dpp::key_wallet::bip32::Error as Bip32Error;
use dash_sdk::dpp::key_wallet::bip32::{
    ChildNumber, DerivationPath, ExtendedPubKey, KeyDerivationType,
};
use dash_sdk::dpp::key_wallet::wallet::Wallet;
use dash_sdk::dpp::key_wallet::wallet::initialization::WalletAccountCreationOptions;
use dash_sdk::dpp::platform_value::BinaryData;
use dash_sdk::dpp::system_data_contracts::SystemDataContract;
use dash_sdk::platform::{Document, Identifier};
use platform_wallet::error::PlatformWalletError;
use platform_wallet::wallet::identity::crypto::contact_info::{
    ContactInfoKeys, derive_contact_info_keys,
};
use platform_wallet::wallet::identity::crypto::decode_private_data;
use platform_wallet::wallet::identity::network::{
    ContactCryptoProvider, ContactInfoOpened, ContactInfoPublishOutcome, ContactInfoSealed,
    SigningScope, WALLET_SIGNING_KEY_TYPES, identity_auth_derivation_path_for_type,
    usable_signing_key,
};
use secp256k1::PublicKey;
use zeroize::Zeroizing;

use crate::backend_task::error::TaskError;
use crate::model::dashpay::ContactDetails;
use crate::model::qualified_identity::QualifiedIdentity;
use crate::model::qualified_identity::encrypted_key_storage::same_key;
use crate::model::wallet::WalletSeedHash;
use crate::wallet_backend::{SecretAccess, SecretScope, WalletBackend};

impl WalletBackend {
    /// Refresh the contact details platform-wallet holds for the identities
    /// of the wallet that manages `owner`. Does nothing when no wallet does.
    pub(crate) async fn dashpay_sync_contact_infos(
        &self,
        owner: &Identifier,
    ) -> Result<(), TaskError> {
        let Some(wallet) = self.find_wallet_for_identity(owner).await else {
            return Ok(());
        };
        wallet
            .identity()
            .dashpay()
            .sync_contact_infos()
            .await
            .map(|_| ())
            .map_err(|source| TaskError::WalletBackend {
                source: Arc::new(source),
            })
    }

    /// The details platform-wallet holds for each of `owner`'s established
    /// contacts. Empty when no wallet manages `owner`.
    pub(crate) async fn dashpay_contact_details(
        &self,
        owner: &Identifier,
    ) -> BTreeMap<Identifier, ContactDetails> {
        let Some(wallet) = self.find_wallet_for_identity(owner).await else {
            return BTreeMap::new();
        };
        let state = wallet.state().await;
        let Some(managed) = state.identity_manager.managed_identity(owner) else {
            return BTreeMap::new();
        };
        managed
            .dashpay()
            .established_contacts()
            .values()
            .map(|contact| {
                (
                    contact.contact_identity_id,
                    ContactDetails {
                        nickname: contact.alias.clone(),
                        note: contact.note.clone(),
                        hidden: contact.is_hidden,
                    },
                )
            })
            .collect()
    }

    /// Save `details` for `contact_id` and publish them through
    /// platform-wallet, which writes the identity's `contactInfo` document,
    /// with the keys `prepared` holds; see [`Self::dashpay_read_contact_infos`].
    ///
    /// # Errors
    ///
    /// Before platform-wallet changes anything: the identity is not managed
    /// by its DashPay wallet or has no wallet identity index
    /// ([`TaskError::ContactInfoIdentityNotFromWallet`]), or `contact_id` is
    /// not an established contact
    /// ([`TaskError::ContactInfoContactNotEstablished`]). A failed save is
    /// classified by [`contact_info_write_error`].
    pub(crate) async fn dashpay_set_contact_info(
        &self,
        identity: &QualifiedIdentity,
        contact_id: &Identifier,
        details: ContactDetails,
        prepared: PreparedContactInfoSave,
    ) -> Result<ContactInfoPublishOutcome, TaskError> {
        let owner = identity.identity.id();
        let (_, wallet) = self
            .dashpay_identity_wallet(identity)
            .await?
            .ok_or(TaskError::ContactInfoIdentityNotFromWallet)?;
        {
            let state = wallet.state().await;
            let managed = state.identity_manager.managed_identity(&owner);
            contact_info_write_index(
                managed.and_then(|managed| managed.identity_index),
                managed.is_some_and(|managed| {
                    managed
                        .dashpay()
                        .established_contacts()
                        .contains_key(contact_id)
                }),
            )?;
        }
        let crypto = prepared
            .crypto
            .ok_or(TaskError::ContactInfoIdentityNotFromWallet)?;
        let signer = PreparedSigner {
            identity,
            key: prepared.signing_key,
        };
        wallet
            .identity()
            .dashpay()
            .set_contact_info_with_external_signer(
                &owner,
                contact_id,
                details.nickname,
                details.note,
                details.hidden,
                &signer,
                &crypto,
            )
            .await
            .map_err(contact_info_write_error)
    }
}

/// A failed contactInfo save, by what the user can do about it.
fn contact_info_write_error(source: PlatformWalletError) -> TaskError {
    match source {
        // Signer, balance and unconfirmed-result causes keep their own variants.
        PlatformWalletError::Sdk(error) => {
            super::classify_sdk_error_or(error, |source| TaskError::DashPayContactInfoWriteFailed {
                source: Arc::new(source),
            })
        }
        PlatformWalletError::InvalidIdentityData(_)
        | PlatformWalletError::NoUsableSigningKey { .. } => {
            TaskError::DashPayContactInfoKeysUnusable {
                source: Arc::new(source),
            }
        }
        source => TaskError::DashPayContactInfoNotSaved {
            source: Arc::new(source),
        },
    }
}

#[cfg(test)]
impl WalletBackend {
    /// Set the details platform-wallet holds for `contact_id`, as a sync from
    /// another device would, without publishing anything.
    pub(crate) async fn set_contact_details_for_tests(
        &self,
        seed_hash: &crate::model::wallet::WalletSeedHash,
        owner: &Identifier,
        contact_id: &Identifier,
        details: ContactDetails,
    ) {
        use platform_wallet::wallet::identity::crypto::ContactInfoPrivateData;
        let wallet = self.resolve_wallet(seed_hash).await.expect("wallet");
        let persister = wallet.persister().clone();
        let mut manager = wallet.wallet_manager().write().await;
        let applied = manager
            .get_wallet_info_mut(&wallet.wallet_id())
            .and_then(|info| info.identity_manager.managed_identity_mut(owner))
            .expect("managed identity")
            .set_contact_metadata(
                contact_id,
                ContactInfoPrivateData {
                    alias_name: details.nickname,
                    note: details.note,
                    display_hidden: details.hidden,
                    accepted_accounts: Vec::new(),
                },
                &persister,
            )
            .expect("metadata saved");
        assert!(applied, "the contact must be established");
    }
}

impl WalletBackend {
    /// The wallet among `identity`'s associated ones that manages it, with
    /// its seed hash. Hydration associates every loaded wallet with every
    /// identity, so the first one is not necessarily the owner.
    ///
    /// # Errors
    ///
    /// No associated wallet manages the identity and one could not be
    /// resolved, so it may be the owner.
    async fn dashpay_identity_wallet(
        &self,
        identity: &QualifiedIdentity,
    ) -> Result<Option<(WalletSeedHash, Arc<platform_wallet::PlatformWallet>)>, TaskError> {
        let owner = identity.identity.id();
        let mut unresolved = None;
        for seed_hash in identity.associated_wallets.keys() {
            match self.resolve_wallet(seed_hash).await {
                Ok(wallet) => {
                    let manages = wallet
                        .state()
                        .await
                        .identity_manager
                        .managed_identity(&owner)
                        .is_some();
                    if manages {
                        return Ok(Some((*seed_hash, wallet)));
                    }
                }
                Err(error) => {
                    unresolved.get_or_insert(error);
                }
            }
        }
        unresolved.map_or(Ok(None), Err)
    }

    /// Read what `identity`'s `contactInfo` `documents` (oldest first) hold,
    /// and with `save` prepare the keys a save publishes with.
    ///
    /// Every key comes from one secret session per wallet, so each wallet's
    /// password is asked at most once: the managing wallet's session derives
    /// the DIP-0015 keys of every document (and with `save`, of the slot a
    /// new document takes, plus the signing key), and every wallet in
    /// [`legacy_key_wallets`] order derives the legacy-root keys. Only that
    /// CPU work runs while a seed is decrypted; documents are opened, and a
    /// save published, with the derived keys afterwards.
    ///
    /// Published details are read with platform-wallet's keys and codec, the
    /// newest per contact winning; documents that do not open are skipped.
    /// They are empty when the identity has no wallet or wallet identity
    /// index, so none can be DIP-0015 ones.
    ///
    /// # Errors
    ///
    /// In `published`: the managing wallet is not loaded or not registered
    /// ([`TaskError::WalletNotLoaded`], [`TaskError::WalletLockedNotLoaded`],
    /// [`TaskError::WalletStateInconsistent`]), or its seed could not be used,
    /// for example because the password prompt was cancelled. In `legacy`: a
    /// wallet's seed could not be used.
    pub(crate) async fn dashpay_read_contact_infos(
        &self,
        identity: &QualifiedIdentity,
        documents: &[Document],
        save: bool,
    ) -> ContactInfoRead {
        // A wallet that cannot be resolved is an error: a save keeps every
        // field it does not replace from this read, so an empty result here
        // would publish empty fields. Display callers degrade explicitly.
        let managing = self.dashpay_identity_wallet(identity).await;
        let (managing_hash, identity_index) = match &managing {
            Ok(Some((seed_hash, wallet))) => {
                let state = wallet.state().await;
                let index = state
                    .identity_manager
                    .managed_identity(&identity.identity.id())
                    .and_then(|managed| managed.identity_index);
                (Some(*seed_hash), index)
            }
            _ => (None, None),
        };
        let network = identity.network;
        let coordinates = contact_info_coordinates(documents);
        let seal = save
            .then(|| next_contact_info_coordinate(&identity.identity, &coordinates))
            .flatten();
        let indices: BTreeSet<u32> = documents
            .iter()
            .filter_map(|document| document_index(document, "derivationEncryptionKeyIndex"))
            .collect();
        let mut published = match managing {
            Ok(_) => Ok(None),
            Err(error) if !documents.is_empty() => Err(error),
            Err(_) => Ok(None),
        };
        let (mut legacy, mut legacy_error, mut signing_key) = (Vec::new(), None, None);
        for seed_hash in legacy_key_wallets(managing_hash, identity.dashpay_wallet_seed_hash()) {
            let is_managing = Some(seed_hash) == managing_hash;
            if documents.is_empty() && !(save && is_managing) {
                continue;
            }
            let fallback = save.then(|| (self.secret_access().clone(), seed_hash));
            let derived = self
                .secret_access()
                .with_secret_session(&SecretScope::HdSeed { seed_hash }, async |session| {
                    let plaintext = session.plaintext();
                    let seed = plaintext
                        .expose_hd_seed()
                        .ok_or(TaskError::ContactWalletSeedUnavailable)?;
                    let crypto = identity_index
                        .filter(|_| is_managing)
                        .map(|identity_index| {
                            let coordinates = coordinates.iter().copied().chain(seal);
                            ContactInfoCrypto::derive(seed, network, identity_index, coordinates)
                                .with_fallback(fallback)
                        });
                    let signing_key = (save && is_managing)
                        .then(|| prepare_signing_key(identity, seed_hash, seed))
                        .flatten();
                    Ok((
                        LegacyKeys::derive(seed, network, &indices),
                        crypto,
                        signing_key,
                    ))
                })
                .await;
            match derived {
                Ok((keys, crypto, key)) => {
                    legacy.push(keys);
                    if is_managing {
                        published = Ok(crypto);
                        signing_key = key;
                    }
                }
                Err(error) if is_managing => {
                    published = Err(error);
                    // TaskError is not Clone; the read reports `published`'s error first.
                    legacy_error = Some(TaskError::WalletLocked);
                    break;
                }
                Err(error) => legacy_error = Some(error),
            }
        }
        let (published, crypto) = match published {
            Ok(Some(crypto)) => (
                Ok(open_contact_info_documents(&crypto, documents).await),
                Some(crypto),
            ),
            Ok(None) => (Ok(PublishedContactInfos::default()), None),
            Err(error) => (Err(error), None),
        };
        ContactInfoRead {
            published,
            legacy: legacy_error.map_or(Ok(legacy), Err),
            save: PreparedContactInfoSave {
                crypto: crypto.filter(|_| save),
                signing_key,
            },
        }
    }
}

/// The details published `contactInfo` documents hold, from the newest
/// document per contact.
#[derive(Debug, Default, PartialEq)]
pub(crate) struct PublishedContactInfos {
    details: BTreeMap<Identifier, ContactDetails>,
    /// Contacts whose newest document opens to their id but whose details do
    /// not decrypt or decode. It may also hold ids of no contact, from
    /// documents sealed under another key.
    unreadable: BTreeSet<Identifier>,
}

impl PublishedContactInfos {
    /// Take the published details for `contact_id`, and whether they are
    /// unreadable. Unreadable details stand in as hidden: their hidden flag
    /// cannot be read, and must not be taken as cleared.
    pub(crate) fn take(&mut self, contact_id: &Identifier) -> Option<(ContactDetails, bool)> {
        if self.unreadable.remove(contact_id) {
            let hidden = ContactDetails {
                hidden: true,
                ..Default::default()
            };
            return Some((hidden, true));
        }
        self.details
            .remove(contact_id)
            .map(|details| (details, false))
    }
}

/// What [`WalletBackend::dashpay_read_contact_infos`] read and prepared.
pub(crate) struct ContactInfoRead {
    /// The published details; an error when the managing wallet could not be
    /// resolved or its seed used. A save must not guess past it; the
    /// contacts list may.
    pub(crate) published: Result<PublishedContactInfos, TaskError>,
    /// Legacy-root keys, one entry per wallet that may have sealed legacy
    /// documents; an error when a wallet's seed could not be used.
    pub(crate) legacy: Result<Vec<LegacyKeys>, TaskError>,
    /// What a save publishes with; empty for a read.
    pub(crate) save: PreparedContactInfoSave,
}

/// The managing wallet's DIP-0015 keys and the signing key, derived before a
/// save reads anything and held until it has published.
#[derive(Default)]
pub(crate) struct PreparedContactInfoSave {
    crypto: Option<ContactInfoCrypto>,
    signing_key: Option<PreparedKey>,
}

/// One wallet's legacy-root key pairs (encToUserId, privateData), by
/// derivation index.
pub(crate) struct LegacyKeys(BTreeMap<u32, Option<Box<LegacyKeyPair>>>);

/// A legacy-root (encToUserId, privateData) key pair.
pub(crate) type LegacyKeyPair = (Zeroizing<[u8; 32]>, Zeroizing<[u8; 32]>);

impl LegacyKeys {
    /// The pairs of `indices`; `None` where one cannot be derived.
    fn derive(seed: &[u8; 64], network: Network, indices: &BTreeSet<u32>) -> Self {
        let pair = |index| super::derive_contact_info_encryption_keys(seed, network, index);
        Self(
            indices
                .iter()
                .map(|&index| (index, pair(index).ok().map(Box::new)))
                .collect(),
        )
    }

    /// The key pair for `derivation_index`.
    ///
    /// # Errors
    ///
    /// [`TaskError::ContactKeyDerivationFailed`] when the index cannot be
    /// derived.
    pub(crate) fn get(&self, derivation_index: u32) -> Result<LegacyKeyPair, TaskError> {
        match self.0.get(&derivation_index) {
            Some(Some(pair)) => Ok((**pair).clone()),
            _ => Err(TaskError::ContactKeyDerivationFailed {
                source: Box::new(Bip32Error::InvalidChildNumber(derivation_index)),
            }),
        }
    }
}

/// The wallets whose seed may have sealed legacy-key documents: the one that
/// manages the identity, then the lowest associated seed hash, which older
/// versions used, when it differs.
pub(crate) fn legacy_key_wallets(
    owner: Option<WalletSeedHash>,
    first_associated: Option<WalletSeedHash>,
) -> Vec<WalletSeedHash> {
    let mut wallets: Vec<WalletSeedHash> = owner.into_iter().collect();
    wallets.extend(first_associated.filter(|hash| Some(*hash) != owner));
    wallets
}

/// Every `(rootEncryptionKeyIndex, derivationEncryptionKeyIndex)` the
/// documents use, as platform-wallet reads them.
fn contact_info_coordinates(documents: &[Document]) -> BTreeSet<(u32, u32)> {
    documents
        .iter()
        .filter_map(|document| {
            Some((
                document_index(document, "rootEncryptionKeyIndex")?,
                document_index(document, "derivationEncryptionKeyIndex")?,
            ))
        })
        .collect()
}

fn document_index(document: &Document, name: &str) -> Option<u32> {
    use dash_sdk::dpp::document::DocumentV0Getters;
    document.properties().get(name)?.to_integer::<u32>().ok()
}

/// Where platform-wallet seals a contact's first document: under the
/// identity's first enabled ECDSA encryption key, one past the highest
/// derivation index stored there.
// TODO(upstream): use platform-wallet's `select_own_encryption_key` once it is
// public, instead of restating it here.
fn next_contact_info_coordinate(
    identity: &Identity,
    coordinates: &BTreeSet<(u32, u32)>,
) -> Option<(u32, u32)> {
    let root = identity.public_keys().values().find(|key| {
        key.purpose() == Purpose::ENCRYPTION
            && key.key_type() == KeyType::ECDSA_SECP256K1
            && key.disabled_at().is_none()
    })?;
    let root = root.id();
    let highest = coordinates
        .iter()
        .filter(|(key_id, _)| *key_id == root)
        .map(|(_, index)| *index)
        .max();
    Some((root, highest.map_or(Some(0), |index| index.checked_add(1))?))
}

/// An identity key resolved from the managing wallet's seed, for one save.
struct PreparedKey {
    public_key: IdentityPublicKey,
    private_key: Zeroizing<[u8; 32]>,
}

/// The key platform-wallet signs a `contactInfo` write with, when it is an
/// ECDSA key the managing wallet derives and its private half matches the
/// public one. Any other key is left to the identity's own signer.
fn prepare_signing_key(
    identity: &QualifiedIdentity,
    seed_hash: WalletSeedHash,
    seed: &[u8; 64],
) -> Option<PreparedKey> {
    let public_key = usable_signing_key(
        &identity.identity,
        identity,
        Purpose::AUTHENTICATION,
        &[SecurityLevel::HIGH, SecurityLevel::CRITICAL],
        &WALLET_SIGNING_KEY_TYPES,
        SigningScope::DocumentType {
            contract_id: SystemDataContract::Dashpay.id(),
            document_type_name: "contactInfo",
        },
    )
    .ok()??;
    if !matches!(
        public_key.key_type(),
        KeyType::ECDSA_SECP256K1 | KeyType::ECDSA_HASH160
    ) {
        return None;
    }
    let wallets: Vec<_> = identity.associated_wallets.values().cloned().collect();
    let keys = &identity.private_keys;
    let (_, private_key) = keys
        .candidates(public_key)
        .filter(|placement| keys.wallet_seed_hash_for(placement) == Some(seed_hash))
        .find_map(|placement| {
            keys.get_resolve_with_seed(&placement, &wallets, seed, identity.network)
                .ok()
                .flatten()
        })?;
    matches!(
        public_key.validate_private_key_bytes(&private_key, identity.network),
        Ok(true)
    )
    .then(|| PreparedKey {
        public_key: public_key.clone(),
        private_key,
    })
}

/// Signs with the prepared key, and with the identity's own signer for any
/// other key.
struct PreparedSigner<'a> {
    identity: &'a QualifiedIdentity,
    key: Option<PreparedKey>,
}

impl std::fmt::Debug for PreparedSigner<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PreparedSigner")
            .field(
                "prepared_key_id",
                &self.key.as_ref().map(|key| key.public_key.id()),
            )
            .finish_non_exhaustive()
    }
}

#[async_trait::async_trait]
impl Signer<IdentityPublicKey> for PreparedSigner<'_> {
    async fn sign(
        &self,
        identity_public_key: &IdentityPublicKey,
        data: &[u8],
    ) -> Result<BinaryData, ProtocolError> {
        match &self.key {
            Some(key) if same_key(&key.public_key, identity_public_key) => {
                Ok(dashcore_signer::sign(data, key.private_key.as_slice())?
                    .to_vec()
                    .into())
            }
            _ => self.identity.sign(identity_public_key, data).await,
        }
    }

    async fn sign_create_witness(
        &self,
        identity_public_key: &IdentityPublicKey,
        data: &[u8],
    ) -> Result<AddressWitness, ProtocolError> {
        self.identity
            .sign_create_witness(identity_public_key, data)
            .await
    }

    fn can_sign_with(&self, identity_public_key: &IdentityPublicKey) -> bool {
        self.identity.can_sign_with(identity_public_key)
    }
}

/// Open `documents` (oldest first) through `crypto`; the newest document per
/// contact wins, readable or not.
// TODO(upstream): https://github.com/dashpay/platform/issues/5595 — replace
// with a platform-wallet contactInfo-only, provider-backed read for seedless
// wallets once one exists; platform-wallet's own drain is crate-private and
// runs unrelated contact work.
async fn open_contact_info_documents(
    crypto: &ContactInfoCrypto,
    documents: &[Document],
) -> PublishedContactInfos {
    let mut opened = PublishedContactInfos::default();
    for document in documents {
        let Some(stored) = StoredContactInfo::of(document) else {
            continue;
        };
        let Ok(root_path) = identity_auth_derivation_path_for_type(
            crypto.network,
            KeyDerivationType::ECDSA,
            crypto.identity_index,
            stored.root_index,
        ) else {
            continue;
        };
        let (contact_id, data) = match crypto
            .contact_info_open(
                &root_path,
                stored.derivation_index,
                &stored.enc_to_user_id,
                stored.private_data,
            )
            .await
        {
            Ok(contact) => (
                contact.contact_id,
                decode_private_data(&contact.private_data).ok(),
            ),
            // The contact id still opens: the document is that contact's,
            // with details that do not decrypt.
            Err(_) => match crypto.keys(&root_path, stored.derivation_index).await {
                Ok(keys) => (
                    platform_encryption::decrypt_enc_to_user_id(
                        &keys.enc_to_user_id_key,
                        &stored.enc_to_user_id,
                    ),
                    None,
                ),
                Err(_) => continue,
            },
        };
        let contact_id = Identifier::from(contact_id);
        match data {
            Some(data) => {
                opened.unreadable.remove(&contact_id);
                opened.details.insert(
                    contact_id,
                    ContactDetails {
                        nickname: data.alias_name,
                        note: data.note,
                        hidden: data.display_hidden,
                    },
                );
            }
            None => {
                opened.details.remove(&contact_id);
                opened.unreadable.insert(contact_id);
            }
        }
    }
    opened
}

/// The `contactInfo` fields a read needs.
struct StoredContactInfo<'a> {
    root_index: u32,
    derivation_index: u32,
    enc_to_user_id: [u8; 32],
    private_data: &'a [u8],
}

impl<'a> StoredContactInfo<'a> {
    fn of(document: &'a Document) -> Option<Self> {
        use dash_sdk::dpp::document::DocumentV0Getters;
        use dash_sdk::dpp::platform_value::Value;
        let properties = document.properties();
        let bytes = |name: &str| match properties.get(name)? {
            Value::Bytes(bytes) => Some(bytes.as_slice()),
            Value::Bytes32(bytes) => Some(bytes.as_slice()),
            _ => None,
        };
        Some(Self {
            root_index: document_index(document, "rootEncryptionKeyIndex")?,
            derivation_index: document_index(document, "derivationEncryptionKeyIndex")?,
            enc_to_user_id: bytes("encToUserId")?.try_into().ok()?,
            private_data: bytes("privateData")?,
        })
    }
}

/// The wallet identity index a contact details write derives beneath,
/// checked before platform-wallet changes any local state.
fn contact_info_write_index(
    identity_index: Option<u32>,
    contact_is_established: bool,
) -> Result<u32, TaskError> {
    let identity_index = identity_index.ok_or(TaskError::ContactInfoIdentityNotFromWallet)?;
    if !contact_is_established {
        return Err(TaskError::ContactInfoContactNotEstablished);
    }
    Ok(identity_index)
}

/// Seals and opens `contactInfo` ciphertexts for one wallet identity, with
/// keys derived up front; it holds no seed.
pub(crate) struct ContactInfoCrypto {
    network: Network,
    identity_index: u32,
    keys: std::sync::Mutex<KeyMap>,
    /// For a save: the managing wallet, which derives a slot not derived up
    /// front, and the next few at its root, in one more secret session.
    fallback: Option<(SecretAccess, WalletSeedHash)>,
    /// Set once a fallback session fails, a cancelled prompt included.
    fallback_failed: AtomicBool,
}

/// Keys by (root key id, derivation index); `None` where derivation failed.
type KeyMap = BTreeMap<(u32, u32), Option<Box<ContactInfoKeys>>>;

/// How many slots one fallback session derives at a root.
const FALLBACK_SLOTS: u32 = 4;

impl ContactInfoCrypto {
    /// Derive the keys of every `(root key id, derivation index)` in
    /// `coordinates` from `seed`.
    pub(crate) fn derive(
        seed: &[u8; 64],
        network: Network,
        identity_index: u32,
        coordinates: impl IntoIterator<Item = (u32, u32)>,
    ) -> Self {
        Self {
            network,
            identity_index,
            keys: std::sync::Mutex::new(derive_keys(seed, network, identity_index, coordinates)),
            fallback: None,
            fallback_failed: AtomicBool::new(false),
        }
    }

    /// Every coordinate the tests use: roots 0 to 3, derivation indices 0 to 7.
    #[cfg(test)]
    pub(crate) fn new(seed: &[u8; 64], network: Network, identity_index: u32) -> Self {
        let coordinates = (0..4).flat_map(|root| (0..8).map(move |index| (root, index)));
        Self::derive(seed, network, identity_index, coordinates)
    }

    fn with_fallback(mut self, fallback: Option<(SecretAccess, WalletSeedHash)>) -> Self {
        self.fallback = fallback;
        self
    }

    /// The two AES keys beneath `root_path`, derived by platform-wallet.
    ///
    /// `root_path` must be one of this identity's key paths: any other root is
    /// refused, so a request can never select another identity's keys.
    #[expect(
        clippy::result_large_err,
        reason = "ContactCryptoProvider fixes PlatformWalletError as the error type"
    )]
    async fn keys(
        &self,
        root_path: &DerivationPath,
        derivation_index: u32,
    ) -> Result<ContactInfoKeys, PlatformWalletError> {
        let key_id = match root_path.len().checked_sub(1).map(|last| root_path[last]) {
            Some(ChildNumber::Hardened(index)) => index.get(),
            _ => return Err(foreign_root()),
        };
        let own_root = identity_auth_derivation_path_for_type(
            self.network,
            KeyDerivationType::ECDSA,
            self.identity_index,
            key_id,
        )?;
        if own_root != *root_path {
            return Err(foreign_root());
        }
        let coordinate = (key_id, derivation_index);
        let known = self.lock_keys().contains_key(&coordinate);
        let fallback = (!self.fallback_failed.load(Ordering::Relaxed))
            .then_some(self.fallback.as_ref())
            .flatten();
        if !known && let Some((access, seed_hash)) = fallback {
            // Documents stored after this save's fetch take the next slots at
            // a root: one more session derives this one and the few after it.
            let next = derivation_index..derivation_index.saturating_add(FALLBACK_SLOTS);
            let coordinates = next.map(|index| (key_id, index));
            let derived = access
                .with_secret(
                    &SecretScope::HdSeed {
                        seed_hash: *seed_hash,
                    },
                    |plaintext| {
                        let seed = plaintext
                            .expose_hd_seed()
                            .ok_or(TaskError::ContactWalletSeedUnavailable)?;
                        Ok(derive_keys(
                            seed,
                            self.network,
                            self.identity_index,
                            coordinates,
                        ))
                    },
                )
                .await;
            match derived {
                Ok(derived) => self.lock_keys().extend(derived),
                // The user's answer for this save: never asked again.
                Err(error) => {
                    self.fallback_failed.store(true, Ordering::Relaxed);
                    return Err(PlatformWalletError::KeyDerivation(error.to_string()));
                }
            }
        }
        self.lock_keys()
            .get(&coordinate)
            .and_then(Option::as_ref)
            .map(|keys| ContactInfoKeys {
                enc_to_user_id_key: keys.enc_to_user_id_key.clone(),
                private_data_key: keys.private_data_key.clone(),
            })
            .ok_or_else(|| {
                PlatformWalletError::KeyDerivation(
                    "contactInfo keys for this document could not be derived".to_string(),
                )
            })
    }

    fn lock_keys(&self) -> std::sync::MutexGuard<'_, KeyMap> {
        self.keys
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
    }
}

/// The keys of every coordinate, by platform-wallet's derivation; `None`
/// where one cannot be derived.
fn derive_keys(
    seed: &[u8; 64],
    network: Network,
    identity_index: u32,
    coordinates: impl IntoIterator<Item = (u32, u32)>,
) -> KeyMap {
    let wallet = Wallet::from_seed_bytes(*seed, network, WalletAccountCreationOptions::None).ok();
    coordinates
        .into_iter()
        .map(|(root, index)| {
            let keys = wallet.as_ref().and_then(|wallet| {
                derive_contact_info_keys(wallet, network, identity_index, root, index).ok()
            });
            // Boxed, so map reshuffles move a pointer, not key bytes.
            let keys = keys.map(Box::new);
            ((root, index), keys)
        })
        .collect()
}

fn foreign_root() -> PlatformWalletError {
    PlatformWalletError::InvalidParameter(
        "contactInfo root is not a key path of this identity".to_string(),
    )
}

fn fallback_cancelled() -> PlatformWalletError {
    PlatformWalletError::KeyDerivation(
        "contactInfo keys were not derived: the password prompt failed earlier in this save"
            .to_string(),
    )
}

/// The provider serves `contactInfo` only; contact requests, invitations and
/// auto-accept keys go through their own paths.
fn not_contact_info() -> PlatformWalletError {
    PlatformWalletError::InvalidParameter(
        "this crypto provider serves contactInfo only".to_string(),
    )
}

#[async_trait::async_trait]
impl ContactCryptoProvider for ContactInfoCrypto {
    async fn receiving_xpub(
        &self,
        _path: &DerivationPath,
    ) -> Result<ExtendedPubKey, PlatformWalletError> {
        Err(not_contact_info())
    }

    async fn ecdh_shared_secret(
        &self,
        _path: &DerivationPath,
        _peer: &PublicKey,
    ) -> Result<Zeroizing<[u8; 32]>, PlatformWalletError> {
        Err(not_contact_info())
    }

    async fn export_auto_accept_private_key(
        &self,
        _path: &DerivationPath,
    ) -> Result<EcdsaSecretKey, PlatformWalletError> {
        Err(not_contact_info())
    }

    async fn export_invitation_private_key(
        &self,
        _path: &DerivationPath,
    ) -> Result<EcdsaSecretKey, PlatformWalletError> {
        Err(not_contact_info())
    }

    async fn account_reference(
        &self,
        _path: &DerivationPath,
        _compact_xpub: &[u8],
        _account_index: u32,
        _version: u32,
    ) -> Result<u32, PlatformWalletError> {
        Err(not_contact_info())
    }

    async fn unmask_account_reference(
        &self,
        _path: &DerivationPath,
        _compact_xpub: &[u8],
        _account_reference: u32,
    ) -> Result<(u32, u32), PlatformWalletError> {
        Err(not_contact_info())
    }

    async fn contact_info_seal(
        &self,
        root_path: &DerivationPath,
        derivation_index: u32,
        contact_id: &[u8; 32],
        private_data_plaintext: &[u8],
        private_data_iv: &[u8; 16],
    ) -> Result<ContactInfoSealed, PlatformWalletError> {
        // An open the cancel skipped may have been the contact's document.
        if self.fallback_failed.load(Ordering::Relaxed) {
            return Err(fallback_cancelled());
        }
        let keys = self.keys(root_path, derivation_index).await?;
        Ok(ContactInfoSealed {
            enc_to_user_id: platform_encryption::encrypt_enc_to_user_id(
                &keys.enc_to_user_id_key,
                contact_id,
            ),
            private_data: platform_encryption::encrypt_private_data(
                &keys.private_data_key,
                private_data_iv,
                private_data_plaintext,
            ),
        })
    }

    async fn contact_info_open(
        &self,
        root_path: &DerivationPath,
        derivation_index: u32,
        enc_to_user_id: &[u8; 32],
        private_data_blob: &[u8],
    ) -> Result<ContactInfoOpened, PlatformWalletError> {
        let keys = self.keys(root_path, derivation_index).await?;
        let private_data =
            platform_encryption::decrypt_private_data(&keys.private_data_key, private_data_blob)
                .map_err(|error| {
                    PlatformWalletError::InvalidIdentityData(format!(
                        "contactInfo privateData could not be decrypted: {error}"
                    ))
                })?;
        Ok(ContactInfoOpened {
            contact_id: platform_encryption::decrypt_enc_to_user_id(
                &keys.enc_to_user_id_key,
                enc_to_user_id,
            ),
            private_data,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Generated each run, so no seed bytes are committed.
    static SEED: std::sync::LazyLock<[u8; 64]> = std::sync::LazyLock::new(rand::random);
    const NETWORK: Network = Network::Testnet;
    const IDENTITY_INDEX: u32 = 1;

    fn root(identity_index: u32, key_id: u32) -> DerivationPath {
        identity_auth_derivation_path_for_type(
            NETWORK,
            KeyDerivationType::ECDSA,
            identity_index,
            key_id,
        )
        .expect("root path")
    }

    fn upstream_keys(key_id: u32, derivation_index: u32) -> ContactInfoKeys {
        let wallet = Wallet::from_seed_bytes(*SEED, NETWORK, WalletAccountCreationOptions::None)
            .expect("wallet");
        derive_contact_info_keys(&wallet, NETWORK, IDENTITY_INDEX, key_id, derivation_index)
            .expect("upstream keys")
    }

    /// What this provider seals, platform-wallet's own keys open: the
    /// documents are readable by every client that uses platform-wallet.
    #[tokio::test]
    async fn sealed_details_open_with_platform_wallet_keys() {
        let crypto = ContactInfoCrypto::new(&SEED, NETWORK, IDENTITY_INDEX);
        let contact = [7u8; 32];
        let iv = [3u8; 16];

        let sealed = crypto
            .contact_info_seal(&root(IDENTITY_INDEX, 2), 5, &contact, b"note", &iv)
            .await
            .expect("seal");

        let keys = upstream_keys(2, 5);
        assert_eq!(
            platform_encryption::decrypt_enc_to_user_id(
                &keys.enc_to_user_id_key,
                &sealed.enc_to_user_id
            ),
            contact
        );
        assert_eq!(
            platform_encryption::decrypt_private_data(&keys.private_data_key, &sealed.private_data)
                .expect("decrypt"),
            b"note"
        );
    }

    /// A document platform-wallet sealed opens here.
    #[tokio::test]
    async fn opens_what_platform_wallet_sealed() {
        let crypto = ContactInfoCrypto::new(&SEED, NETWORK, IDENTITY_INDEX);
        let keys = upstream_keys(2, 0);
        let contact = [9u8; 32];
        let enc = platform_encryption::encrypt_enc_to_user_id(&keys.enc_to_user_id_key, &contact);
        let blob =
            platform_encryption::encrypt_private_data(&keys.private_data_key, &[1; 16], b"alias");

        let opened = crypto
            .contact_info_open(&root(IDENTITY_INDEX, 2), 0, &enc, &blob)
            .await
            .expect("open");

        assert_eq!(opened.contact_id, contact);
        assert_eq!(opened.private_data, b"alias");
    }

    fn stored_document(
        id: u8,
        key_id: u32,
        derivation_index: u32,
        sealed: &ContactInfoSealed,
    ) -> Document {
        use dash_sdk::dpp::document::DocumentV0;
        use dash_sdk::dpp::platform_value::Value;
        Document::V0(DocumentV0 {
            id: Identifier::from([id; 32]),
            properties: BTreeMap::from([
                ("rootEncryptionKeyIndex".to_string(), Value::U32(key_id)),
                (
                    "derivationEncryptionKeyIndex".to_string(),
                    Value::U32(derivation_index),
                ),
                (
                    "encToUserId".to_string(),
                    Value::Bytes(sealed.enc_to_user_id.to_vec()),
                ),
                (
                    "privateData".to_string(),
                    Value::Bytes(sealed.private_data.clone()),
                ),
            ]),
            ..Default::default()
        })
    }

    async fn sealed(
        crypto: &ContactInfoCrypto,
        derivation_index: u32,
        contact: [u8; 32],
        details: ContactDetails,
    ) -> ContactInfoSealed {
        use platform_wallet::wallet::identity::crypto::{
            ContactInfoPrivateData, encode_private_data,
        };
        let plaintext = encode_private_data(&ContactInfoPrivateData {
            alias_name: details.nickname,
            note: details.note,
            display_hidden: details.hidden,
            accepted_accounts: Vec::new(),
        });
        crypto
            .contact_info_seal(
                &root(IDENTITY_INDEX, 2),
                derivation_index,
                &contact,
                &plaintext,
                &[4; 16],
            )
            .await
            .expect("seal")
    }

    /// DIP-0015 documents are read back without platform-wallet
    /// holding the seed; the newest per contact wins, and documents that do
    /// not open (another key root, or garbage) give no details and are not
    /// fatal.
    #[tokio::test]
    async fn dip15_documents_are_read_back_newest_first() {
        let crypto = ContactInfoCrypto::new(&SEED, NETWORK, IDENTITY_INDEX);
        let note = |text: &str| ContactDetails {
            note: Some(text.into()),
            ..Default::default()
        };
        let older = sealed(&crypto, 0, [7; 32], note("older")).await;
        let newer = sealed(&crypto, 1, [7; 32], note("newer")).await;
        let hidden = sealed(
            &crypto,
            2,
            [8; 32],
            ContactDetails {
                hidden: true,
                ..Default::default()
            },
        )
        .await;
        let unreadable = ContactInfoSealed {
            enc_to_user_id: [1; 32],
            private_data: vec![9; 48],
        };
        let documents = [
            stored_document(1, 2, 0, &older),
            stored_document(2, 2, 9, &unreadable),
            stored_document(3, 2, 1, &newer),
            stored_document(4, 2, 2, &hidden),
        ];

        let opened = open_contact_info_documents(&crypto, &documents).await;

        assert_eq!(
            opened.details,
            BTreeMap::from([
                (Identifier::from([7; 32]), note("newer")),
                (
                    Identifier::from([8; 32]),
                    ContactDetails {
                        hidden: true,
                        ..Default::default()
                    }
                ),
            ])
        );
    }

    /// A newest document that names its contact but whose details do not
    /// decrypt or decode is not skipped in favour of an older readable one:
    /// the contact stays hidden, marked unreadable, since its hidden flag
    /// cannot be read.
    #[tokio::test]
    async fn an_unreadable_newest_document_keeps_its_contact_hidden() {
        let crypto = ContactInfoCrypto::new(&SEED, NETWORK, IDENTITY_INDEX);
        let shown = ContactDetails {
            note: Some("older".into()),
            ..Default::default()
        };
        let older = sealed(&crypto, 0, [7; 32], shown.clone()).await;
        let mut undecryptable = sealed(&crypto, 1, [7; 32], shown.clone()).await;
        undecryptable.private_data = vec![9; 48];
        let older_other = sealed(&crypto, 2, [8; 32], shown.clone()).await;
        let undecodable = {
            let keys = crypto
                .keys(&root(IDENTITY_INDEX, 2), 3)
                .await
                .expect("own root keys");
            ContactInfoSealed {
                enc_to_user_id: platform_encryption::encrypt_enc_to_user_id(
                    &keys.enc_to_user_id_key,
                    &[8; 32],
                ),
                private_data: platform_encryption::encrypt_private_data(
                    &keys.private_data_key,
                    &[4; 16],
                    &[0xFF; 40],
                ),
            }
        };
        let documents = [
            stored_document(1, 2, 0, &older),
            stored_document(2, 2, 1, &undecryptable),
            stored_document(3, 2, 2, &older_other),
            stored_document(4, 2, 3, &undecodable),
        ];

        let mut opened = open_contact_info_documents(&crypto, &documents).await;

        let hidden = ContactDetails {
            hidden: true,
            ..Default::default()
        };
        for contact in [[7; 32], [8; 32]] {
            assert_eq!(
                opened.take(&Identifier::from(contact)),
                Some((hidden.clone(), true)),
                "{contact:?}"
            );
        }
    }

    /// A root that belongs to another wallet identity is refused.
    #[tokio::test]
    async fn another_identitys_root_is_refused() {
        let crypto = ContactInfoCrypto::new(&SEED, NETWORK, IDENTITY_INDEX);
        let result = crypto
            .contact_info_seal(&root(IDENTITY_INDEX + 1, 2), 0, &[0; 32], b"", &[0; 16])
            .await;
        assert!(matches!(
            result,
            Err(PlatformWalletError::InvalidParameter(_))
        ));
    }

    /// A write is refused before platform-wallet runs when the identity has no
    /// wallet index or the contact is not established.
    #[test]
    fn a_write_needs_a_wallet_identity_and_an_established_contact() {
        assert!(matches!(
            contact_info_write_index(None, true),
            Err(TaskError::ContactInfoIdentityNotFromWallet)
        ));
        assert!(matches!(
            contact_info_write_index(Some(3), false),
            Err(TaskError::ContactInfoContactNotEstablished)
        ));
        assert_eq!(contact_info_write_index(Some(3), true).expect("index"), 3);
    }

    /// An identity whose wallet cannot be resolved is
    /// an error, not "no details published". A save reads this baseline for
    /// every field it keeps, so an empty one would publish empty fields.
    #[tokio::test]
    async fn an_unresolved_wallet_is_an_error_not_an_empty_baseline() {
        use crate::model::wallet::Wallet as DetWallet;
        use std::sync::RwLock;
        let dir = tempfile::tempdir().expect("temp dir");
        let context = crate::context::test_support::wired_test_app_context(dir.path()).await;
        let backend = context.wallet_backend().expect("backend wired");
        let wallet = DetWallet::new_from_seed(*SEED, NETWORK, None, None).expect("wallet");
        let mut identity =
            crate::context::test_support::bare_user_identity(Identifier::from([5; 32]), NETWORK);
        identity.associated_wallets =
            BTreeMap::from([(wallet.seed_hash(), Arc::new(RwLock::new(wallet)))]);
        let crypto = ContactInfoCrypto::new(&SEED, NETWORK, IDENTITY_INDEX);
        let sealed = crypto
            .contact_info_seal(&root(IDENTITY_INDEX, 2), 0, &[7; 32], b"", &[0; 16])
            .await
            .expect("seal");

        let result = backend
            .dashpay_read_contact_infos(&identity, &[stored_document(1, 2, 0, &sealed)], false)
            .await
            .published;

        assert!(
            matches!(result, Err(TaskError::WalletNotLoaded { .. })),
            "{result:?}"
        );
    }

    /// Legacy documents are opened with the owning wallet first, then with
    /// the lowest associated wallet older versions sealed them with.
    #[test]
    fn legacy_documents_are_opened_with_the_owner_then_the_older_choice() {
        let (owner, older) = ([2; 32], [1; 32]);
        assert_eq!(legacy_key_wallets(Some(owner), Some(older)), [owner, older]);
        assert_eq!(legacy_key_wallets(Some(owner), Some(owner)), [owner]);
        assert_eq!(legacy_key_wallets(None, Some(older)), [older]);
        assert!(legacy_key_wallets(None, None).is_empty());
    }

    /// An identity whose key 1, with public data `key_data`, is held as a
    /// reference into the (loaded) wallet of `seed`, at its master key.
    fn identity_holding_wallet_key(
        seed: [u8; 64],
        key_data: Vec<u8>,
    ) -> (QualifiedIdentity, IdentityPublicKey, WalletSeedHash) {
        use crate::model::wallet::Wallet as DetWallet;
        let wallet = DetWallet::new_from_seed(seed, NETWORK, None, None).expect("wallet");
        let seed_hash = wallet.seed_hash();
        let key = crate::context::test_support::identity_public_key(
            1,
            Purpose::AUTHENTICATION,
            SecurityLevel::HIGH,
            KeyType::ECDSA_SECP256K1,
            key_data,
        );
        let mut identity =
            crate::context::test_support::bare_user_identity(Identifier::from([5; 32]), NETWORK);
        identity.identity.add_public_key(key.clone());
        crate::context::test_support::hold_as_wallet_reference(&mut identity, 1, seed_hash);
        identity.associated_wallets =
            BTreeMap::from([(seed_hash, Arc::new(std::sync::RwLock::new(wallet)))]);
        (identity, key, seed_hash)
    }

    fn master_key(seed: &[u8; 64]) -> (Vec<u8>, Zeroizing<[u8; 32]>) {
        use dash_sdk::dpp::key_wallet::bip32::ExtendedPrivKey;
        let master = ExtendedPrivKey::new_master(NETWORK, seed).expect("master key");
        let public = dash_sdk::dpp::dashcore::PublicKey::new(master.private_key.public_key());
        (public.to_bytes(), master.private_key.to_bytes())
    }

    /// A save signs with the key prepared from the managing wallet's seed in
    /// its session, so signing asks for nothing: the identity here has no
    /// secret access, and its own signer could not sign with this key.
    #[tokio::test]
    async fn a_save_signs_with_the_key_prepared_from_the_wallet() {
        let seed = crate::test_support::keys::seed();
        let (public, private) = master_key(&seed);
        let (identity, key, seed_hash) = identity_holding_wallet_key(seed, public);

        let prepared = prepare_signing_key(&identity, seed_hash, &seed).expect("prepared key");
        let signer = PreparedSigner {
            identity: &identity,
            key: Some(prepared),
        };

        let signature = signer.sign(&key, b"contactInfo").await.expect("signed");
        let expected =
            dashcore_signer::sign(b"contactInfo", private.as_slice()).expect("reference");
        assert_eq!(signature, BinaryData::from(expected.to_vec()));
        assert!(identity.sign(&key, b"contactInfo").await.is_err());
    }

    /// A key whose private half does not match its public data is not
    /// prepared; the identity's own signer answers for it instead.
    #[tokio::test]
    async fn a_mismatched_key_is_left_to_the_identitys_signer() {
        let seed = crate::test_support::keys::seed();
        let (other_public, _) = master_key(&crate::test_support::keys::seed());
        let (identity, key, seed_hash) = identity_holding_wallet_key(seed, other_public);

        assert!(prepare_signing_key(&identity, seed_hash, &seed).is_none());
        let signer = PreparedSigner {
            identity: &identity,
            key: None,
        };
        assert_eq!(
            signer
                .sign(&key, b"x")
                .await
                .map_err(|error| error.to_string()),
            identity
                .sign(&key, b"x")
                .await
                .map_err(|error| error.to_string())
        );
    }

    /// A prepared key signs only for its own public key; any other key is
    /// left to the identity's own signer.
    #[tokio::test]
    async fn a_prepared_key_does_not_sign_for_another_key() {
        let seed = crate::test_support::keys::seed();
        let (public, _) = master_key(&seed);
        let (identity, _, seed_hash) = identity_holding_wallet_key(seed, public);
        let prepared = prepare_signing_key(&identity, seed_hash, &seed).expect("prepared key");
        let signer = PreparedSigner {
            identity: &identity,
            key: Some(prepared),
        };
        let (other_public, _) = master_key(&crate::test_support::keys::seed());
        let other = crate::context::test_support::identity_public_key(
            2,
            Purpose::AUTHENTICATION,
            SecurityLevel::HIGH,
            KeyType::ECDSA_SECP256K1,
            other_public,
        );

        assert_eq!(
            signer
                .sign(&other, b"x")
                .await
                .map_err(|error| error.to_string()),
            identity
                .sign(&other, b"x")
                .await
                .map_err(|error| error.to_string())
        );
    }

    use crate::wallet_backend::secret_prompt::test_support::{ScriptedAnswer, TestPrompt};

    const PASSWORD: &str = "contact-prepare-password";

    /// A wired backend holding one locked wallet of `seed`, protected with
    /// [`PASSWORD`], whose password prompts `answers` reply to in order.
    struct ProtectedWallet {
        prompt: Arc<TestPrompt>,
        backend: Arc<WalletBackend>,
        seed_hash: WalletSeedHash,
        handle: Arc<std::sync::RwLock<crate::model::wallet::Wallet>>,
    }

    impl ProtectedWallet {
        async fn new(
            dir: &std::path::Path,
            seed: [u8; 64],
            answers: impl IntoIterator<Item = ScriptedAnswer>,
        ) -> Self {
            use crate::model::secret::Secret;
            use crate::model::wallet::Wallet as DetWallet;
            use crate::model::wallet::birth_height::WalletOrigin;
            let context = crate::context::test_support::test_app_context(dir);
            let prompt = Arc::new(TestPrompt::new(answers));
            context.install_secret_prompt(prompt.clone());
            let (tx, _rx) = tokio::sync::mpsc::channel(32);
            context
                .ensure_wallet_backend(crate::utils::egui_mpsc::SenderAsync::new(
                    tx,
                    context.egui_ctx().clone(),
                ))
                .await
                .expect("wire wallet backend");
            let backend = context.wallet_backend().expect("backend wired");
            let password = Secret::new(PASSWORD);
            let wallet = DetWallet::new_from_seed(seed, NETWORK, Some("a".into()), Some(&password))
                .expect("wallet");
            let (seed_hash, handle) = context
                .register_wallet(wallet, &seed, WalletOrigin::Imported)
                .expect("register wallet");
            backend
                .register_wallet_from_seed(&seed_hash, &seed, Some(0))
                .await
                .expect("register upstream wallet");
            // Registration keeps the seed unlocked; the tests start locked.
            backend
                .secret_access()
                .forget(&SecretScope::HdSeed { seed_hash });
            Self {
                prompt,
                backend,
                seed_hash,
                handle,
            }
        }

        /// A save's crypto with the keys of `coordinates` derived up front
        /// from `seed`; any other request goes to the fallback session.
        fn crypto(
            &self,
            seed: &[u8; 64],
            coordinates: impl IntoIterator<Item = (u32, u32)>,
        ) -> ContactInfoCrypto {
            ContactInfoCrypto::derive(seed, NETWORK, IDENTITY_INDEX, coordinates)
                .with_fallback(Some((self.backend.secret_access().clone(), self.seed_hash)))
        }
    }

    /// Documents another device stores during a save take the next slots at
    /// one root; one fallback session derives them all, so platform-wallet
    /// opening one and sealing the next asks for the password once.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn one_fallback_session_serves_the_next_slots() {
        let dir = tempfile::tempdir().expect("temp dir");
        let seed = crate::test_support::keys::seed();
        let wallet = ProtectedWallet::new(
            dir.path(),
            seed,
            std::iter::repeat_with(|| ScriptedAnswer::once(PASSWORD)).take(4),
        )
        .await;
        let crypto = wallet.crypto(&seed, []);
        let asked_before = wallet.prompt.ask_count();

        let stored = crypto
            .contact_info_seal(&root(IDENTITY_INDEX, 2), 5, &[7; 32], b"", &[0; 16])
            .await
            .expect("seal the stored slot");
        crypto
            .contact_info_open(
                &root(IDENTITY_INDEX, 2),
                5,
                &stored.enc_to_user_id,
                &stored.private_data,
            )
            .await
            .expect("open it");
        crypto
            .contact_info_seal(&root(IDENTITY_INDEX, 2), 6, &[8; 32], b"", &[0; 16])
            .await
            .expect("seal the next slot");

        assert_eq!(wallet.prompt.ask_count() - asked_before, 1);
    }

    /// A cancelled fallback prompt is the user's answer for the whole save:
    /// it is not asked again, so a skipped open cannot lead platform-wallet
    /// to seal a second document for the contact.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_cancelled_fallback_prompt_is_not_asked_again() {
        let dir = tempfile::tempdir().expect("temp dir");
        let seed = crate::test_support::keys::seed();
        let answers = [ScriptedAnswer::Cancel, ScriptedAnswer::once(PASSWORD)];
        let wallet = ProtectedWallet::new(dir.path(), seed, answers).await;
        let crypto = wallet.crypto(&seed, []);
        let asked_before = wallet.prompt.ask_count();

        let opened = crypto
            .contact_info_open(&root(IDENTITY_INDEX, 2), 5, &[0; 32], &[0; 48])
            .await;
        let sealed = crypto
            .contact_info_seal(&root(IDENTITY_INDEX, 3), 0, &[8; 32], b"", &[0; 16])
            .await;

        assert!(opened.is_err() && sealed.is_err());
        assert_eq!(wallet.prompt.ask_count() - asked_before, 1);
    }

    /// After a cancelled fallback, not even a slot derived up front is
    /// sealed: the document platform-wallet could not open may be the
    /// contact's, and sealing would give the contact a second one.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn nothing_is_sealed_after_a_cancelled_fallback() {
        let dir = tempfile::tempdir().expect("temp dir");
        let seed = crate::test_support::keys::seed();
        let wallet = ProtectedWallet::new(dir.path(), seed, [ScriptedAnswer::Cancel]).await;
        let crypto = wallet.crypto(&seed, [(2, 0)]);

        let opened = crypto
            .contact_info_open(&root(IDENTITY_INDEX, 3), 0, &[0; 32], &[0; 48])
            .await;
        let sealed = crypto
            .contact_info_seal(&root(IDENTITY_INDEX, 2), 0, &[8; 32], b"", &[0; 16])
            .await;

        assert!(opened.is_err());
        assert!(sealed.is_err(), "sealed a second document after a cancel");
    }

    /// A save's read prepares, in the managing wallet's one session, the keys
    /// of the slot a new document takes and the identity signing key, so
    /// sealing a new document and signing it ask for no password again.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_save_read_prepares_the_new_slot_and_the_signing_key() {
        use dash_sdk::dpp::version::PlatformVersion;
        let dir = tempfile::tempdir().expect("temp dir");
        let seed = crate::test_support::keys::seed();
        let wallet = ProtectedWallet::new(
            dir.path(),
            seed,
            std::iter::repeat_with(|| ScriptedAnswer::once(PASSWORD)).take(8),
        )
        .await;
        let (prompt, backend, seed_hash) = (&wallet.prompt, &wallet.backend, wallet.seed_hash);
        let handle = wallet.handle.clone();
        let owner = Identifier::from([0x11; 32]);
        let platform_identity =
            Identity::create_basic_identity(owner, PlatformVersion::latest()).expect("identity");
        backend
            .ensure_identity_managed(&seed_hash, &platform_identity, IDENTITY_INDEX)
            .await
            .expect("manage identity");

        let (public, private) = master_key(&seed);
        let auth = crate::context::test_support::identity_public_key(
            1,
            Purpose::AUTHENTICATION,
            SecurityLevel::HIGH,
            KeyType::ECDSA_SECP256K1,
            public,
        );
        let encryption = crate::context::test_support::identity_public_key(
            2,
            Purpose::ENCRYPTION,
            SecurityLevel::MEDIUM,
            KeyType::ECDSA_SECP256K1,
            vec![2; 33],
        );
        let mut identity = crate::context::test_support::bare_user_identity(owner, NETWORK);
        identity.identity.add_public_key(auth.clone());
        identity.identity.add_public_key(encryption);
        crate::context::test_support::hold_as_wallet_reference(&mut identity, 1, seed_hash);
        identity.associated_wallets = BTreeMap::from([(seed_hash, handle)]);
        let reference = ContactInfoCrypto::new(&seed, NETWORK, IDENTITY_INDEX);
        let stored = stored_document(
            1,
            2,
            3,
            &sealed(&reference, 3, [7; 32], ContactDetails::default()).await,
        );
        let asked_before = prompt.ask_count();

        let read = backend
            .dashpay_read_contact_infos(&identity, &[stored], true)
            .await;
        assert!(read.published.is_ok(), "published read");
        assert_eq!(prompt.ask_count() - asked_before, 1, "one session");

        let PreparedContactInfoSave {
            crypto,
            signing_key,
        } = read.save;
        let crypto = crypto.expect("prepared crypto");
        // A new document takes (encryption key 2, one past index 3).
        let new_slot = crypto
            .contact_info_seal(&root(IDENTITY_INDEX, 2), 4, &[8; 32], b"note", &[1; 16])
            .await
            .expect("seal the new slot");
        let wallet = Wallet::from_seed_bytes(seed, NETWORK, WalletAccountCreationOptions::None)
            .expect("key wallet");
        let keys = derive_contact_info_keys(&wallet, NETWORK, IDENTITY_INDEX, 2, 4).expect("keys");
        assert_eq!(
            platform_encryption::decrypt_enc_to_user_id(
                &keys.enc_to_user_id_key,
                &new_slot.enc_to_user_id
            ),
            [8; 32]
        );
        let signer = PreparedSigner {
            identity: &identity,
            key: signing_key,
        };
        let signature = signer.sign(&auth, b"contactInfo").await.expect("signed");
        let expected =
            dashcore_signer::sign(b"contactInfo", private.as_slice()).expect("reference");
        assert_eq!(signature, BinaryData::from(expected.to_vec()));
        assert_eq!(
            prompt.ask_count() - asked_before,
            1,
            "sealing the new slot and signing ask nothing more"
        );
    }

    /// Everything other than contactInfo is refused rather than served.
    #[tokio::test]
    async fn other_crypto_requests_are_refused() {
        let crypto = ContactInfoCrypto::new(&SEED, NETWORK, IDENTITY_INDEX);
        let path = root(IDENTITY_INDEX, 0);
        assert!(crypto.receiving_xpub(&path).await.is_err());
        assert!(crypto.export_auto_accept_private_key(&path).await.is_err());
        assert!(crypto.export_invitation_private_key(&path).await.is_err());
        assert!(crypto.account_reference(&path, &[], 0, 0).await.is_err());
        assert!(
            crypto
                .unmask_account_reference(&path, &[], 0)
                .await
                .is_err()
        );
    }

    /// A failed save keeps the cause the user can act on: SDK errors are
    /// classified as elsewhere in the app, missing keys and local storage
    /// failures get their own variants.
    #[test]
    fn a_failed_save_is_reported_by_cause() {
        use crate::backend_task::error::SigningKeyUnavailableCause;
        let signer = contact_info_write_error(PlatformWalletError::Sdk(dash_sdk::Error::Protocol(
            dash_sdk::dpp::ProtocolError::Generic(format!(
                "{}key 3",
                SigningKeyUnavailableCause::KeyMissing.marker()
            )),
        )));
        let keys =
            contact_info_write_error(PlatformWalletError::InvalidIdentityData("no key".into()));
        let no_signing_key = contact_info_write_error(PlatformWalletError::NoUsableSigningKey {
            identity_id: Identifier::from([1; 32]),
            purposes: Vec::new(),
            security_levels: Vec::new(),
            key_types: Vec::new(),
            transition: "contactInfo".into(),
        });
        let local = contact_info_write_error(PlatformWalletError::Persistence("disk".into()));

        assert!(
            matches!(signer, TaskError::IdentitySigningKeyMissing { .. }),
            "{signer:?}"
        );
        assert!(matches!(
            keys,
            TaskError::DashPayContactInfoKeysUnusable { .. }
        ));
        assert!(matches!(
            no_signing_key,
            TaskError::DashPayContactInfoKeysUnusable { .. }
        ));
        assert!(matches!(
            local,
            TaskError::DashPayContactInfoNotSaved { .. }
        ));
    }

    /// With several wallets loaded, every identity carries them all in
    /// `associated_wallets`, so the lowest seed hash is not necessarily the
    /// wallet that manages the identity. Published details must still be read,
    /// and saved, with the managing wallet.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn published_details_are_read_with_the_wallet_that_manages_the_identity() {
        use crate::model::wallet::Wallet as DetWallet;
        use crate::model::wallet::birth_height::WalletOrigin;
        use dash_sdk::dpp::identity::Identity;
        use dash_sdk::dpp::version::PlatformVersion;
        let dir = tempfile::tempdir().expect("temp dir");
        let context = crate::context::test_support::wired_test_app_context(dir.path()).await;
        let backend = context.wallet_backend().expect("backend wired");
        let mut wallets = Vec::new();
        for label in ["a", "b"] {
            let seed = crate::test_support::keys::seed();
            let wallet =
                DetWallet::new_from_seed(seed, NETWORK, Some(label.into()), None).expect("wallet");
            let (hash, handle) = context
                .register_wallet(wallet, &seed, WalletOrigin::Imported)
                .expect("register wallet");
            backend
                .register_wallet_from_seed(&hash, &seed, Some(0))
                .await
                .expect("register upstream wallet");
            wallets.push((hash, handle, seed));
        }
        wallets.sort_by_key(|wallet| wallet.0);
        let (owner_hash, _, owner_seed) = wallets[1].clone();
        let owner = Identifier::from([0x11; 32]);
        let platform_identity =
            Identity::create_basic_identity(owner, PlatformVersion::latest()).expect("identity");
        backend
            .ensure_identity_managed(&owner_hash, &platform_identity, IDENTITY_INDEX)
            .await
            .expect("manage identity");
        let mut identity = crate::context::test_support::bare_user_identity(owner, NETWORK);
        for (hash, handle, _) in &wallets {
            identity.associated_wallets.insert(*hash, handle.clone());
        }
        assert_ne!(identity.dashpay_wallet_seed_hash(), Some(owner_hash));

        let crypto = ContactInfoCrypto::new(&owner_seed, NETWORK, IDENTITY_INDEX);
        let details = ContactDetails {
            note: Some("published".into()),
            ..Default::default()
        };
        let document =
            stored_document(1, 2, 0, &sealed(&crypto, 0, [7; 32], details.clone()).await);

        // Control: with only the owning wallet associated, the document reads.
        let mut owner_only = identity.clone();
        owner_only
            .associated_wallets
            .retain(|hash, _| *hash == owner_hash);
        let mut control = backend
            .dashpay_read_contact_infos(&owner_only, std::slice::from_ref(&document), false)
            .await
            .published
            .expect("read with the owning wallet only");
        assert_eq!(
            control.take(&Identifier::from([7; 32])),
            Some((details.clone(), false))
        );

        let mut opened = backend
            .dashpay_read_contact_infos(&identity, &[document], false)
            .await
            .published
            .expect("read");

        assert_eq!(
            opened.take(&Identifier::from([7; 32])),
            Some((details.clone(), false))
        );
        // A save resolves the same wallet, so it gets past the identity to
        // the contact check.
        assert!(matches!(
            backend
                .dashpay_set_contact_info(
                    &identity,
                    &Identifier::from([7; 32]),
                    details,
                    PreparedContactInfoSave::default(),
                )
                .await,
            Err(TaskError::ContactInfoContactNotEstablished)
        ));
    }
}
