//! DashPay domain types shared by the `WalletBackend` adapter, backend tasks,
//! and the UI. Pure data — no I/O, no SDK calls.

use dash_sdk::dpp::document::DocumentV0Getters;
use dash_sdk::platform::{Document, Identifier};
use serde::{Deserialize, Serialize};

use super::validation::{TextLengthError, validate_char_count};
use crate::backend_task::error::TaskError;

/// Independent reads used to populate an identity's contact lists.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum ContactsLoadKind {
    Contacts,
    Requests,
}

/// Maximum number of characters stored in a DashPay payment memo.
pub const MAX_PAYMENT_MEMO_CHARS: usize = 100;
/// Maximum number of characters stored in a contact-request account label.
pub const MAX_ACCOUNT_LABEL_CHARS: usize = 100;

/// Validate an optional DashPay payment memo.
pub fn validate_payment_memo(memo: &str) -> Result<(), TextLengthError> {
    validate_char_count(memo, 0, MAX_PAYMENT_MEMO_CHARS)
}

/// Validate a DashPay contact-request account label.
pub fn validate_account_label(label: &str) -> Result<(), TextLengthError> {
    validate_char_count(label, 0, MAX_ACCOUNT_LABEL_CHARS)
}

/// Application limit for a contact's private note, in UTF-8 bytes.
/// The encrypted `contactInfo` payload encodes its length with CompactSize.
pub const MAX_CONTACT_NOTE_BYTES: usize = u8::MAX as usize;
/// DashPay contract limit for the encrypted contact-info payload, including its IV.
pub const MAX_CONTACT_INFO_ENCRYPTED_BYTES: usize = 2048;

/// A private contact note exceeds the application's size limit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("This note is too long. Shorten it to save it.")]
pub struct ContactNoteTooLong {
    /// Size of the note in UTF-8 bytes.
    pub bytes: usize,
    /// Largest note size the application accepts.
    pub max: usize,
}

/// Validate a contact's private note. The limit counts UTF-8 bytes, not
/// characters, because that is what the payload stores.
pub fn validate_contact_note(note: &str) -> Result<(), ContactNoteTooLong> {
    let bytes = note.len();
    if bytes > MAX_CONTACT_NOTE_BYTES {
        return Err(ContactNoteTooLong {
            bytes,
            max: MAX_CONTACT_NOTE_BYTES,
        });
    }
    Ok(())
}

/// DIP-0015 publishes contact details only once the owner has this many
/// established contacts; until then a save stays on this device and is free.
pub const MIN_CONTACTS_TO_PUBLISH_DETAILS: usize = 2;

/// Whether saving contact details publishes them to Platform, and so pays a
/// fee, for an owner with `contacts` established contacts.
pub fn contact_details_save_publishes(contacts: usize) -> bool {
    contacts >= MIN_CONTACTS_TO_PUBLISH_DETAILS
}

/// The recipient (`toUserId`) of a DashPay `contactRequest` document.
///
/// Returns `None` when the field is absent or does not hold a readable
/// identifier — a malformed document. Callers decide what that means for them:
/// the request lists keep such a row (they cannot prove it was resolved), while
/// the cancel path refuses to act on one.
pub fn contact_request_recipient(document: &Document) -> Option<Identifier> {
    document
        .properties()
        .get("toUserId")
        .and_then(|value| value.to_identifier().ok())
}

/// A completed profile operation, tied to its owner and shared cache revision.
#[derive(Debug, Clone)]
pub struct ProfileSnapshot {
    pub network: dash_sdk::dpp::dashcore::Network,
    pub owner: Identifier,
    pub revision: u64,
    /// Display name, biography, and avatar URL; `None` is authoritative absence.
    pub profile: Option<(String, String, String)>,
}

/// DashPay profile data — the local snapshot of an identity's published profile.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StoredProfile {
    pub identity_id: Vec<u8>,
    pub display_name: Option<String>,
    pub bio: Option<String>,
    pub avatar_url: Option<String>,
    pub avatar_hash: Option<Vec<u8>>,
    pub avatar_fingerprint: Option<Vec<u8>>,
    pub avatar_bytes: Option<Vec<u8>>,
    pub public_message: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
}

/// What a contact details write does to one optional detail.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum ContactInfoField<T> {
    /// Keep the value currently saved for the contact.
    #[default]
    Preserve,
    /// Store this value, including `None` when clearing an optional field.
    Replace(T),
}

/// The private details an identity keeps about one contact: its nickname,
/// note, and whether it is hidden.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ContactDetails {
    pub nickname: Option<String>,
    pub note: Option<String>,
    pub hidden: bool,
}

impl ContactDetails {
    /// Whether nothing is saved for the contact.
    pub fn is_empty(&self) -> bool {
        self.nickname.is_none() && self.note.is_none() && !self.hidden
    }
}

/// Explicit field-by-field intent for a contact details write.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContactInfoUpdate {
    /// Nickname update intent.
    pub nickname: ContactInfoField<Option<String>>,
    /// Note update intent.
    pub note: ContactInfoField<Option<String>>,
    /// Visibility update intent.
    pub display_hidden: ContactInfoField<bool>,
}

impl ContactInfoUpdate {
    /// Change visibility while preserving every unrelated contact detail.
    pub fn visibility(display_hidden: bool) -> Self {
        Self {
            nickname: ContactInfoField::Preserve,
            note: ContactInfoField::Preserve,
            display_hidden: ContactInfoField::Replace(display_hidden),
        }
    }

    /// Replace only the private note, preserving the latest stored contact details.
    pub fn note(note: Option<String>) -> Self {
        Self {
            note: ContactInfoField::Replace(note),
            display_hidden: ContactInfoField::Preserve,
            ..Self::visibility(false)
        }
    }

    /// Replace every editable field with caller-owned values.
    pub fn replace_all(
        nickname: Option<String>,
        note: Option<String>,
        display_hidden: bool,
    ) -> Self {
        Self {
            nickname: ContactInfoField::Replace(nickname),
            note: ContactInfoField::Replace(note),
            display_hidden: ContactInfoField::Replace(display_hidden),
        }
    }

    /// Whether the update keeps the saved nickname or note.
    pub fn keeps_text(&self) -> bool {
        matches!(self.nickname, ContactInfoField::Preserve)
            || matches!(self.note, ContactInfoField::Preserve)
    }

    /// Whether the update only unhides the contact.
    pub fn unhides_only(&self) -> bool {
        matches!(self.nickname, ContactInfoField::Preserve)
            && matches!(self.note, ContactInfoField::Preserve)
            && matches!(self.display_hidden, ContactInfoField::Replace(false))
    }

    /// Replace only the fields that differ between `opened`, the details an
    /// editor started from, and `edited`, what the user left in it; every
    /// other field keeps the latest saved value.
    ///
    /// An editor that starts from a local copy must save this way: replacing
    /// a field the user did not touch would overwrite a newer value saved
    /// from another device with the local copy's older one.
    pub fn edits(opened: &ContactDetails, edited: ContactDetails) -> Self {
        fn field<T: PartialEq>(opened: &T, edited: T) -> ContactInfoField<T> {
            if *opened == edited {
                ContactInfoField::Preserve
            } else {
                ContactInfoField::Replace(edited)
            }
        }
        Self {
            nickname: field(&opened.nickname, edited.nickname),
            note: field(&opened.note, edited.note),
            display_hidden: field(&opened.hidden, edited.hidden),
        }
    }

    /// The details to save: `current` with this update's replacements.
    pub fn apply_to(&self, current: ContactDetails) -> ContactDetails {
        fn pick<T: Clone>(field: &ContactInfoField<T>, current: T) -> T {
            match field {
                ContactInfoField::Preserve => current,
                ContactInfoField::Replace(value) => value.clone(),
            }
        }
        ContactDetails {
            nickname: pick(&self.nickname, current.nickname),
            note: pick(&self.note, current.note),
            hidden: pick(&self.display_hidden, current.hidden),
        }
    }
}

/// Relationship state of a DashPay contact.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContactStatus {
    Pending,
    Accepted,
    Blocked,
}

/// Direction of a DashPay contact request relative to the local identity.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContactRequestDirection {
    Sent,
    Received,
}

/// Lifecycle state of a DashPay contact request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContactRequestStatus {
    Pending,
    Accepted,
    Rejected,
    Expired,
}

/// Direction of a DashPay payment relative to the local identity.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PaymentDirection {
    Sent,
    Received,
}

/// Lifecycle state of a DashPay payment.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PaymentStatus {
    Pending,
    Confirmed,
    Failed,
}

/// DashPay contact — an accepted or pending relationship between two identities.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StoredContact {
    pub owner_identity_id: Vec<u8>,
    pub contact_identity_id: Vec<u8>,
    pub username: Option<String>,
    pub display_name: Option<String>,
    pub avatar_url: Option<String>,
    pub public_message: Option<String>,
    pub contact_status: ContactStatus,
    pub created_at: i64,
    pub updated_at: i64,
    pub last_seen: Option<i64>,
}

/// DashPay contact request — pending, accepted, rejected, or expired.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StoredContactRequest {
    pub id: i64,
    pub from_identity_id: Vec<u8>,
    pub to_identity_id: Vec<u8>,
    pub to_username: Option<String>,
    pub account_label: Option<String>,
    pub request_type: ContactRequestDirection,
    pub status: ContactRequestStatus,
    pub created_at: i64,
    pub responded_at: Option<i64>,
    pub expires_at: Option<i64>,
}

/// DashPay payment record. `amount` is in credits.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StoredPayment {
    pub id: i64,
    pub tx_id: String,
    pub from_identity_id: Vec<u8>,
    pub to_identity_id: Vec<u8>,
    pub amount: i64,
    pub memo: Option<String>,
    pub payment_type: PaymentDirection,
    pub status: PaymentStatus,
    pub created_at: i64,
    pub confirmed_at: Option<i64>,
}

/// DashPay contact address index tracking per DIP-0015.
///
/// Tracks address indices used for sending to / receiving from a specific
/// contact, plus how many addresses have been registered with the bloom filter.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContactAddressIndex {
    pub owner_identity_id: Vec<u8>,
    pub contact_identity_id: Vec<u8>,
    /// Next address index to use when sending TO this contact.
    pub next_send_index: u32,
    /// Highest address index seen when receiving FROM this contact (for bloom filter).
    pub highest_receive_index: u32,
    /// Number of addresses registered in the bloom filter for this contact.
    pub bloom_registered_count: u32,
}

/// A received output observed on-chain that may be an incoming DashPay
/// contact payment.
///
/// The [`EventBridge`](crate::wallet_backend::EventBridge) extracts these
/// from freshly-seen wallet transactions and hands them to the
/// detect-match-record path, which resolves each `address` against the
/// per-identity DashPay address map. Outputs whose address is not a
/// registered contact-receiving address are ignored — this carries every
/// received output, not only the DashPay ones, so the detector owns the
/// matching decision.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DetectedIncomingOutput {
    /// Hex transaction id of the observed transaction.
    pub txid: String,
    /// Index of this output within the transaction (the `vout`). A single
    /// transaction can pay two different contact addresses, so the payment is
    /// keyed by `(txid, vout)` — `txid` alone would let the second output
    /// overwrite the first.
    pub vout: u32,
    /// Base58 receiving address the output paid into.
    pub address: String,
    /// Output value in duffs.
    pub amount_duffs: u64,
}

/// Build the storage key that distinguishes each output of one transaction.
///
/// Upstream `record_dashpay_payment` keys its payment map by an opaque `tx_id`
/// `String` with last-write-wins semantics, so two contact outputs in the same
/// transaction would collide on the bare txid. Keying by `"{txid}:{vout}"`
/// keeps every output a distinct record while remaining an idempotent upsert
/// per `(txid, vout)` on re-scan.
pub fn payment_storage_key(txid: &str, vout: u32) -> String {
    format!("{txid}:{vout}")
}

/// Recover the bare transaction id from a [`payment_storage_key`].
///
/// Splits on the last `:` and validates that the suffix is a `vout` integer;
/// returns the input unchanged when it carries no `:vout` suffix (a plain txid,
/// e.g. a legacy or sent-payment record keyed by txid alone). The transaction
/// id itself never contains a `:`, so the last-colon split is unambiguous.
pub fn payment_txid_from_storage_key(key: &str) -> &str {
    match key.rsplit_once(':') {
        Some((txid, vout)) if !vout.is_empty() && vout.bytes().all(|b| b.is_ascii_digit()) => txid,
        _ => key,
    }
}

/// A cached avatar image, stored DET-side so avatars survive offline and are
/// not re-fetched from the network on every contact view.
///
/// Keyed by the avatar URL. The raw image `bytes` are validated before
/// caching, so a cache hit can be decoded directly. `sha256` is the content
/// hash used to detect a changed image at the same URL (cache invalidation),
/// and `fetched_at_ms` is the wall-clock fetch time for age-based eviction.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CachedAvatar {
    /// Raw, already-validated image bytes.
    pub bytes: Vec<u8>,
    /// SHA-256 of `bytes` — detects a content change at the same URL.
    pub sha256: Vec<u8>,
    /// Unix milliseconds at fetch time, for age-based invalidation.
    pub fetched_at_ms: i64,
}

/// DET-local private contact memo (nickname / notes / hidden flag).
///
/// Mirrors the legacy `contact_private_info` SQLite row shape but lives
/// entirely in the per-network k/v sidecar. No upstream counterpart —
/// DashPay carries this state encrypted in `contactInfo` documents, and
/// DET keeps a local plaintext snapshot for offline-friendly display.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContactPrivateInfo {
    pub nickname: String,
    pub notes: String,
    pub is_hidden: bool,
}

/// Maximum `displayName` length in Unicode characters (DIP-0015). Empty is legal.
pub const MAX_DISPLAY_NAME_CHARS: usize = 25;
/// Maximum `publicMessage` (bio) length in Unicode characters (DIP-0015).
pub const MAX_BIO_CHARS: usize = 140;
/// Maximum `avatarUrl` length in Unicode characters (DIP-0015).
pub const MAX_AVATAR_URL_CHARS: usize = 2048;

/// A single DashPay profile field violation, returned by [`validate_profile_fields`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProfileFieldError {
    /// Display name exceeds [`MAX_DISPLAY_NAME_CHARS`].
    DisplayNameTooLong { len: usize, max: usize },
    /// Bio exceeds [`MAX_BIO_CHARS`].
    BioTooLong { len: usize, max: usize },
    /// Avatar URL exceeds [`MAX_AVATAR_URL_CHARS`].
    AvatarUrlTooLong { len: usize, max: usize },
    /// Avatar URL is set but does not start with `http://` or `https://`.
    AvatarUrlInvalidScheme,
}

impl ProfileFieldError {
    /// User-facing, i18n-ready message describing the violation.
    pub fn message(&self) -> String {
        match self {
            ProfileFieldError::DisplayNameTooLong { len, max } => {
                format!("Display name is {len} characters, but the maximum is {max}.")
            }
            ProfileFieldError::BioTooLong { len, max } => {
                format!("Bio is {len} characters, but the maximum is {max}.")
            }
            ProfileFieldError::AvatarUrlTooLong { len, max } => {
                format!("Avatar URL is {len} characters, but the maximum is {max}.")
            }
            ProfileFieldError::AvatarUrlInvalidScheme => {
                "Avatar URL must start with http:// or https://.".to_string()
            }
        }
    }
}

/// Validate DashPay profile fields per DIP-0015, the single source of truth for
/// both the profile editors and the backend enforcement layer.
///
/// Lengths are measured in Unicode characters (`chars().count()`), matching the
/// protocol. Every field may be empty — an unset display name, bio, or avatar is
/// valid. The avatar URL is trimmed before its scheme and length are checked.
/// Returns every violation found (empty when the input is valid).
pub fn validate_profile_fields(
    display_name: &str,
    bio: &str,
    avatar_url: &str,
) -> Vec<ProfileFieldError> {
    let mut errors = Vec::new();

    let name_len = display_name.chars().count();
    if name_len > MAX_DISPLAY_NAME_CHARS {
        errors.push(ProfileFieldError::DisplayNameTooLong {
            len: name_len,
            max: MAX_DISPLAY_NAME_CHARS,
        });
    }

    let bio_len = bio.chars().count();
    if bio_len > MAX_BIO_CHARS {
        errors.push(ProfileFieldError::BioTooLong {
            len: bio_len,
            max: MAX_BIO_CHARS,
        });
    }

    let url = avatar_url.trim();
    let url_len = url.chars().count();
    if url_len > MAX_AVATAR_URL_CHARS {
        errors.push(ProfileFieldError::AvatarUrlTooLong {
            len: url_len,
            max: MAX_AVATAR_URL_CHARS,
        });
    }
    if !url.is_empty() && !url.starts_with("http://") && !url.starts_with("https://") {
        errors.push(ProfileFieldError::AvatarUrlInvalidScheme);
    }

    errors
}

#[cfg(test)]
mod tests {
    use super::*;
    use dash_sdk::dpp::document::{Document as DppDocument, DocumentV0};
    use dash_sdk::dpp::platform_value::Value;
    use std::collections::BTreeMap;

    fn id(byte: u8) -> Identifier {
        Identifier::from_bytes(&[byte; 32]).expect("32-byte identifier")
    }

    #[test]
    fn contact_details_publish_from_two_contacts() {
        assert!(!contact_details_save_publishes(0));
        assert!(!contact_details_save_publishes(1));
        assert!(contact_details_save_publishes(2));
        assert!(contact_details_save_publishes(3));
    }

    /// A `contactRequest`-shaped document. `to` of `None` omits `toUserId`
    /// entirely, modelling a malformed document.
    fn request_doc(to: Option<Identifier>) -> Document {
        let mut properties = BTreeMap::new();
        if let Some(to) = to {
            properties.insert("toUserId".to_string(), Value::Identifier(to.to_buffer()));
        }
        DppDocument::V0(DocumentV0 {
            moderated_at: None,
            moderated_by: None,
            id: id(99),
            owner_id: id(1),
            creator_id: None,
            properties,
            revision: Some(1),
            created_at: None,
            updated_at: None,
            transferred_at: None,
            created_at_block_height: None,
            updated_at_block_height: None,
            transferred_at_block_height: None,
            created_at_core_block_height: None,
            updated_at_core_block_height: None,
            transferred_at_core_block_height: None,
            contract_version: None,
        })
    }

    #[test]
    fn a_contact_note_fits_up_to_the_payload_limit_in_bytes() {
        assert_eq!(MAX_CONTACT_NOTE_BYTES, 255);
        assert_eq!(validate_contact_note(""), Ok(()));
        assert_eq!(validate_contact_note(&"a".repeat(255)), Ok(()));
        assert_eq!(
            validate_contact_note(&"a".repeat(256)),
            Err(ContactNoteTooLong {
                bytes: 256,
                max: 255
            })
        );
        // 128 two-byte letters are 128 characters but 256 bytes.
        assert_eq!(
            validate_contact_note(&"é".repeat(128)),
            Err(ContactNoteTooLong {
                bytes: 256,
                max: 255
            })
        );
    }

    #[test]
    fn a_note_update_replaces_only_the_note() {
        let update = ContactInfoUpdate::note(Some("Met at the meetup".into()));
        assert_eq!(
            update.note,
            ContactInfoField::Replace(Some("Met at the meetup".into()))
        );
        assert_eq!(update.nickname, ContactInfoField::Preserve);
        assert_eq!(update.display_hidden, ContactInfoField::Preserve);

        let cleared = ContactInfoUpdate::note(None);
        assert_eq!(cleared.note, ContactInfoField::Replace(None));
        assert_eq!(cleared.display_hidden, ContactInfoField::Preserve);
    }

    /// A write keeps every detail it does not replace.
    #[test]
    fn an_update_keeps_the_details_it_does_not_replace() {
        let current = ContactDetails {
            nickname: Some("Bao".into()),
            note: Some("old".into()),
            hidden: true,
        };
        assert_eq!(
            ContactInfoUpdate::note(Some("new".into())).apply_to(current.clone()),
            ContactDetails {
                note: Some("new".into()),
                ..current.clone()
            }
        );
        assert_eq!(
            ContactInfoUpdate::visibility(false).apply_to(current.clone()),
            ContactDetails {
                hidden: false,
                ..current.clone()
            }
        );
        assert_eq!(
            ContactInfoUpdate::replace_all(None, None, false).apply_to(current),
            ContactDetails::default()
        );
    }

    /// Only the fields an editor changed are replaced.
    #[test]
    fn edits_replace_only_the_changed_fields() {
        let opened = ContactDetails {
            nickname: Some("Bao".into()),
            note: None,
            hidden: false,
        };
        assert_eq!(
            ContactInfoUpdate::edits(&opened, opened.clone()),
            ContactInfoUpdate {
                nickname: ContactInfoField::Preserve,
                note: ContactInfoField::Preserve,
                display_hidden: ContactInfoField::Preserve,
            }
        );
        assert_eq!(
            ContactInfoUpdate::edits(
                &opened,
                ContactDetails {
                    nickname: None,
                    note: Some("n".into()),
                    hidden: false,
                }
            ),
            ContactInfoUpdate {
                nickname: ContactInfoField::Replace(None),
                note: ContactInfoField::Replace(Some("n".into())),
                display_hidden: ContactInfoField::Preserve,
            }
        );
    }

    #[test]
    fn contact_request_recipient_reads_the_to_user_id() {
        assert_eq!(
            contact_request_recipient(&request_doc(Some(id(2)))),
            Some(id(2))
        );
    }

    #[test]
    fn a_contact_request_without_a_recipient_is_unreadable() {
        // Callers must be able to tell "recipient is X" from "cannot attribute
        // this request" — the latter is what guards the cancel path.
        assert_eq!(contact_request_recipient(&request_doc(None)), None);
    }

    #[test]
    fn storage_key_distinguishes_outputs_of_one_tx() {
        let a = payment_storage_key("abc123", 0);
        let b = payment_storage_key("abc123", 1);
        assert_ne!(a, b, "two outputs of one tx must produce distinct keys");
        assert_eq!(a, "abc123:0");
        assert_eq!(b, "abc123:1");
    }

    #[test]
    fn storage_key_round_trips_to_bare_txid() {
        let key = payment_storage_key("deadbeef", 7);
        assert_eq!(payment_txid_from_storage_key(&key), "deadbeef");
    }

    #[test]
    fn bare_txid_without_vout_suffix_is_returned_unchanged() {
        // A sent-payment / legacy record keyed by txid alone has no ":vout".
        assert_eq!(payment_txid_from_storage_key("plainTxid"), "plainTxid");
    }

    #[test]
    fn non_numeric_suffix_is_not_treated_as_vout() {
        // Defensive: a colon followed by non-digits is not a vout suffix, so the
        // whole string is the txid (txids themselves never contain a colon).
        assert_eq!(payment_txid_from_storage_key("tx:abc"), "tx:abc");
        assert_eq!(payment_txid_from_storage_key("tx:"), "tx:");
    }

    #[test]
    fn valid_profile_fields_report_no_errors() {
        assert!(
            validate_profile_fields("Alex", "A short bio.", "https://example.com/a.png").is_empty()
        );
    }

    #[test]
    fn empty_profile_fields_are_legal() {
        // Every field is optional per DIP-0015 — an empty display name, bio, and
        // avatar URL together are a valid (blank) profile.
        assert!(validate_profile_fields("", "", "").is_empty());
    }

    #[test]
    fn display_name_over_limit_is_rejected() {
        let name = "a".repeat(MAX_DISPLAY_NAME_CHARS + 1);
        let errors = validate_profile_fields(&name, "", "");
        assert_eq!(
            errors,
            vec![ProfileFieldError::DisplayNameTooLong {
                len: MAX_DISPLAY_NAME_CHARS + 1,
                max: MAX_DISPLAY_NAME_CHARS,
            }]
        );
    }

    #[test]
    fn length_is_measured_in_characters_not_bytes() {
        // 25 multi-byte characters are within the 25-character limit even though
        // the byte length far exceeds it — the check must use character count.
        let name: String = "é".repeat(MAX_DISPLAY_NAME_CHARS);
        assert!(
            name.len() > MAX_DISPLAY_NAME_CHARS,
            "precondition: bytes exceed chars"
        );
        assert!(validate_profile_fields(&name, "", "").is_empty());
    }

    #[test]
    fn bio_over_limit_is_rejected() {
        let bio = "b".repeat(MAX_BIO_CHARS + 1);
        assert_eq!(
            validate_profile_fields("", &bio, ""),
            vec![ProfileFieldError::BioTooLong {
                len: MAX_BIO_CHARS + 1,
                max: MAX_BIO_CHARS,
            }]
        );
    }

    #[test]
    fn avatar_url_over_limit_is_rejected() {
        let url = format!("https://example.com/{}", "x".repeat(MAX_AVATAR_URL_CHARS));
        let errors = validate_profile_fields("", "", &url);
        assert!(errors.contains(&ProfileFieldError::AvatarUrlTooLong {
            len: url.chars().count(),
            max: MAX_AVATAR_URL_CHARS,
        }));
    }

    #[test]
    fn avatar_url_without_http_scheme_is_rejected() {
        assert_eq!(
            validate_profile_fields("", "", "ftp://example.com/a.png"),
            vec![ProfileFieldError::AvatarUrlInvalidScheme]
        );
    }

    #[test]
    fn avatar_url_scheme_check_ignores_surrounding_whitespace() {
        assert!(validate_profile_fields("", "", "  https://example.com/a.png  ").is_empty());
    }

    #[test]
    fn dashpay_text_limits_count_characters() {
        assert!(validate_payment_memo(&"é".repeat(100)).is_ok());
        assert!(validate_payment_memo(&"m".repeat(101)).is_err());
        assert!(validate_account_label(&"é".repeat(100)).is_ok());
        assert!(validate_account_label(&"l".repeat(101)).is_err());
    }
}

/// A scanned DashPay contact QR code: DIP-15 `dash:?du=<username>&dapk=<key>`,
/// read with upstream platform-wallet's codecs. The key is the QR owner's
/// auto-accept key, a bearer credential that expires; it signs the
/// auto-accept proof of a contact request sent to the owner.
#[derive(Clone, PartialEq, Eq)]
pub struct ContactQr {
    username: String,
    key_blob: zeroize::Zeroizing<Vec<u8>>,
    expires_at: u32,
}

impl std::fmt::Debug for ContactQr {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ContactQr")
            .field("username", &self.username)
            .field("expires_at", &self.expires_at)
            .finish_non_exhaustive()
    }
}

impl ContactQr {
    /// Reads `uri` as a contact QR code that is still valid at `now_secs`
    /// (Unix seconds).
    ///
    /// # Errors
    ///
    /// [`TaskError::ContactQrInvalid`] when `uri` is not a DIP-15 contact QR
    /// code, [`TaskError::ContactQrExpired`] when its key has expired.
    pub fn parse(uri: &str, now_secs: u64) -> Result<Self, TaskError> {
        use platform_wallet::wallet::identity::crypto::auto_accept::{
            decode_auto_accept_key_blob, parse_dashpay_contact_uri,
        };
        let invalid = |source| TaskError::ContactQrInvalid {
            source: std::sync::Arc::new(source),
        };
        let (username, key_blob) = parse_dashpay_contact_uri(uri.trim()).map_err(invalid)?;
        let key_blob = zeroize::Zeroizing::new(key_blob);
        let (_, expires_at) = decode_auto_accept_key_blob(&key_blob).map_err(invalid)?;
        let qr = Self {
            username,
            key_blob,
            expires_at,
        };
        qr.ensure_unexpired(now_secs)?;
        Ok(qr)
    }

    /// Upstream's rule: a code is valid up to and including its expiry second.
    fn ensure_unexpired(&self, now_secs: u64) -> Result<(), TaskError> {
        if now_secs > u64::from(self.expires_at) {
            return Err(TaskError::ContactQrExpired);
        }
        Ok(())
    }

    /// The QR owner's username, without the `.dash` suffix.
    pub fn username(&self) -> &str {
        &self.username
    }

    /// The owner's full DPNS name, `<username>.dash`.
    pub fn dpns_name(&self) -> String {
        format!("{}.dash", self.username)
    }

    /// When the code stops working, in Unix seconds.
    pub fn expires_at(&self) -> u32 {
        self.expires_at
    }

    /// The auto-accept proof for a contact request `sender` sends to the QR
    /// owner `recipient` with `account_reference`, signed with the code's key
    /// by upstream's `sign_auto_accept_proof`. The proof binds sender,
    /// recipient and account reference, so it is useless for any other
    /// request.
    ///
    /// # Errors
    ///
    /// [`TaskError::ContactQrExpired`] when the code has expired at `now_secs`.
    pub fn sign_proof(
        &self,
        sender: &Identifier,
        recipient: &Identifier,
        account_reference: u32,
        now_secs: u64,
    ) -> Result<Vec<u8>, TaskError> {
        use platform_wallet::wallet::identity::crypto::auto_accept::{
            decode_auto_accept_key_blob, sign_auto_accept_proof,
        };
        self.ensure_unexpired(now_secs)?;
        let (key, expires_at) = decode_auto_accept_key_blob(&self.key_blob).map_err(|source| {
            TaskError::ContactQrInvalid {
                source: std::sync::Arc::new(source),
            }
        })?;
        Ok(sign_auto_accept_proof(
            &key,
            sender,
            recipient,
            account_reference,
            expires_at,
        ))
    }
}

#[cfg(test)]
mod contact_qr_tests {
    use super::*;
    use dash_sdk::dpp::dashcore::Network;
    use dash_sdk::dpp::key_wallet::wallet::Wallet;
    use dash_sdk::dpp::key_wallet::wallet::initialization::WalletAccountCreationOptions;
    use platform_wallet::wallet::identity::crypto::auto_accept::{
        derive_auto_accept_private_key, encode_auto_accept_key_blob, encode_dashpay_contact_uri,
        verify_auto_accept_proof,
    };

    const NETWORK: Network = Network::Testnet;
    const EXPIRY: u32 = 1_900_000_000;

    /// A wallet from a seed generated for this test only.
    fn owner_wallet() -> Wallet {
        Wallet::from_seed_bytes(
            rand::random::<[u8; 64]>(),
            NETWORK,
            WalletAccountCreationOptions::None,
        )
        .expect("a test wallet")
    }

    /// The contact QR code `owner` would hand out, as upstream builds it.
    fn owner_qr(owner: &Wallet) -> String {
        let key = derive_auto_accept_private_key(owner, NETWORK, EXPIRY).expect("a key");
        encode_dashpay_contact_uri("alice", &encode_auto_accept_key_blob(&key, EXPIRY))
    }

    /// Interop: a proof DET signs from an upstream-built QR code verifies with
    /// upstream's verifier against the owner's wallet, and only for the
    /// sender, recipient and account reference it was signed for.
    #[test]
    fn a_proof_from_an_upstream_qr_code_verifies_upstream() {
        let owner = owner_wallet();
        let qr = ContactQr::parse(&owner_qr(&owner), u64::from(EXPIRY) - 60).expect("valid");
        assert_eq!(qr.username(), "alice");
        assert_eq!(qr.dpns_name(), "alice.dash");
        assert_eq!(qr.expires_at(), EXPIRY);

        let sender = Identifier::new([1; 32]);
        let recipient = Identifier::new([2; 32]);
        let proof = qr
            .sign_proof(&sender, &recipient, 7, u64::from(EXPIRY) - 60)
            .expect("a proof");
        let verifies = |sender: &Identifier, recipient: &Identifier, account: u32| {
            verify_auto_accept_proof(&owner, NETWORK, &proof, sender, recipient, account)
                .expect("verifiable")
        };
        assert!(verifies(&sender, &recipient, 7));
        assert!(
            !verifies(&Identifier::new([3; 32]), &recipient, 7),
            "sender"
        );
        assert!(
            !verifies(&sender, &Identifier::new([3; 32]), 7),
            "recipient"
        );
        assert!(!verifies(&sender, &recipient, 8), "account reference");
        assert!(
            !verify_auto_accept_proof(&owner_wallet(), NETWORK, &proof, &sender, &recipient, 7)
                .expect("verifiable"),
            "another wallet's key"
        );
    }

    /// An expired code is refused when read and again when signing.
    #[test]
    fn an_expired_code_is_refused() {
        let uri = owner_qr(&owner_wallet());
        assert!(matches!(
            ContactQr::parse(&uri, u64::from(EXPIRY) + 1),
            Err(TaskError::ContactQrExpired)
        ));
        let qr = ContactQr::parse(&uri, u64::from(EXPIRY)).expect("valid until its expiry");
        assert!(matches!(
            qr.sign_proof(
                &Identifier::new([1; 32]),
                &Identifier::new([2; 32]),
                0,
                u64::from(EXPIRY) + 1
            ),
            Err(TaskError::ContactQrExpired)
        ));
    }

    /// Codes in DET's former `di=<identity>` format, and anything else that
    /// is not a DIP-15 contact code, are refused as invalid.
    #[test]
    fn a_code_that_is_not_dip15_is_invalid() {
        let former = "dash:?di=4EfA9Jrvv3nnCFdSf7fad59851iiTRZ6Wcu6YVJ4iSeF&dapk=1";
        for uri in [former, "dash:?du=alice", "bitcoin:?du=alice&dapk=1", ""] {
            assert!(
                matches!(
                    ContactQr::parse(uri, 0),
                    Err(TaskError::ContactQrInvalid { .. })
                ),
                "{uri}"
            );
        }
    }

    /// The key never shows in debug output.
    #[test]
    fn debug_output_hides_the_key() {
        let qr = ContactQr::parse(&owner_qr(&owner_wallet()), 0).expect("valid");
        let shown = format!("{qr:?}");
        assert!(
            shown.contains("alice") && !shown.contains("key_blob"),
            "{shown}"
        );
    }
}
