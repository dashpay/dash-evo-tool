//! Spending limits and expiry of identity authentication keys (protocol
//! version 14): pure validation for adding a key with limits and for raising
//! the limits of an existing key. It also holds which keys may be added with
//! contract bounds ([`contract_bounds_allowed`]), the other restriction a
//! new key can carry.
//!
//! The rules mirror Platform's so a request it would refuse — and still charge
//! for — is refused here for free:
//! - only AUTHENTICATION keys below MASTER may carry limits;
//! - a budget must be above zero, and an expiry in the future;
//! - an update only raises limits the key already has: a budget grows, an
//!   expiry moves later, and neither can be added to a key without it;
//! - after an update the key must be usable, so an expired key can be
//!   extended but not only topped up.

use dash_sdk::dpp::fee::Credits;
use dash_sdk::dpp::identity::identity_public_key::accessors::v0::IdentityPublicKeyGettersV0;
use dash_sdk::dpp::identity::identity_public_key::accessors::v1::IdentityPublicKeyGettersV1;
use dash_sdk::dpp::identity::identity_public_key::v0::IdentityPublicKeyV0;
use dash_sdk::dpp::identity::identity_public_key::v1::IdentityPublicKeyV1;
use dash_sdk::dpp::identity::{IdentityPublicKey, KeyID, Purpose, SecurityLevel, TimestampMillis};
use std::collections::BTreeMap;
use thiserror::Error;

/// Milliseconds in one day.
pub const DAY_MS: u64 = 24 * 60 * 60 * 1000;

/// The longest validity, in days, a key can be given or extended by at once
/// (about 100 years). Guards against typos, not a Platform rule.
pub const MAX_KEY_VALIDITY_DAYS: u32 = 36_500;

/// Why key limits cannot be set or raised as requested.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum KeyLimitsError {
    #[error(
        "Only authentication keys below the master level can have a spending limit or an expiry. Choose such a key, or remove the limits."
    )]
    NotAllowedForKey {
        purpose: Purpose,
        security_level: SecurityLevel,
    },
    #[error("A spending limit must be above zero. Enter a larger limit, or remove it.")]
    ZeroBudget,
    #[error("Enter the number of days as a whole number, for example 30.")]
    DaysNotANumber,
    #[error("The number of days must be at least 1. Enter a larger number.")]
    ZeroDays,
    #[error("The number of days can be at most {max}. Enter a smaller number.")]
    TooManyDays { max: u32 },
    #[error("This key is disabled, so its limits cannot be changed.")]
    KeyDisabled,
    #[error(
        "Enter an amount to add to the spending limit or a number of days to extend the expiry."
    )]
    NothingToRaise,
    #[error(
        "This key has no spending limit to raise. A spending limit can only be raised, not added to a key."
    )]
    NoBudgetToRaise,
    #[error(
        "This key has no expiry to extend. An expiry can only be extended, not added to a key."
    )]
    NoExpiryToExtend,
    #[error("The amount to add to the spending limit is too large. Enter a smaller amount.")]
    BudgetOverflow,
    #[error("The new expiry is too far in the future. Enter fewer days.")]
    ExpiryOverflow,
    #[error(
        "This key has expired, so raising its spending limit alone would not make it usable. Extend its expiry as well."
    )]
    StillExpired,
    #[error("The key's expiry must be in the future. Choose a later expiry.")]
    ExpiryNotInFuture,
    #[error(
        "This key's limits changed after you reviewed them. Review the new limits and confirm again."
    )]
    LimitsChanged,
    #[error(
        "The key chosen to approve this change can no longer approve it, because this identity's keys changed. Review the change again and confirm it."
    )]
    SignerChanged,
    #[error(
        "Key limits can only be raised. Enter an amount to add to the spending limit or a number of days to extend the expiry."
    )]
    NotARaise,
}

/// Whether a key of this purpose and security level may carry limits.
pub fn limits_allowed(purpose: Purpose, security_level: SecurityLevel) -> bool {
    purpose == Purpose::AUTHENTICATION && security_level != SecurityLevel::MASTER
}

/// Whether a key of this purpose and security level may be bound to a
/// contract: encryption and decryption keys always (per the contract's own
/// rules), authentication keys below MASTER only where the network admits
/// bound authentication keys (`bound_authentication_supported`).
pub fn contract_bounds_allowed(
    purpose: Purpose,
    security_level: SecurityLevel,
    bound_authentication_supported: bool,
) -> bool {
    match purpose {
        Purpose::ENCRYPTION | Purpose::DECRYPTION => true,
        Purpose::AUTHENTICATION => {
            bound_authentication_supported && security_level != SecurityLevel::MASTER
        }
        _ => false,
    }
}

/// Check the limits a key to be added carries, as Platform will, and that
/// it expires within [`MAX_KEY_VALIDITY_DAYS`].
pub fn validate_key_limits(
    key: &IdentityPublicKey,
    now_ms: TimestampMillis,
) -> Result<(), KeyLimitsError> {
    if !key.has_limits() {
        return Ok(());
    }
    if !limits_allowed(key.purpose(), key.security_level()) {
        return Err(KeyLimitsError::NotAllowedForKey {
            purpose: key.purpose(),
            security_level: key.security_level(),
        });
    }
    if key.total_budget() == Some(0) {
        return Err(KeyLimitsError::ZeroBudget);
    }
    if key
        .expires_at()
        .is_some_and(|expires_at| expires_at <= now_ms)
    {
        return Err(KeyLimitsError::ExpiryNotInFuture);
    }
    // The form's bound, re-checked here for every caller: an expiry
    // further away is almost certainly a typo.
    let longest = days_after(now_ms, MAX_KEY_VALIDITY_DAYS).unwrap_or(TimestampMillis::MAX);
    if key
        .expires_at()
        .is_some_and(|expires_at| expires_at > longest)
    {
        return Err(KeyLimitsError::TooManyDays {
            max: MAX_KEY_VALIDITY_DAYS,
        });
    }
    Ok(())
}

/// The key to sign a key limits update with: an enabled MASTER
/// authentication key, else an enabled CRITICAL authentication key with no
/// limits and no contract bounds — among those `can_sign` accepts. Platform
/// refuses any other signer.
pub fn key_limits_update_signer<'a>(
    keys: impl IntoIterator<Item = &'a IdentityPublicKey>,
    can_sign: impl Fn(&IdentityPublicKey) -> bool,
) -> Option<&'a IdentityPublicKey> {
    let candidates: Vec<&IdentityPublicKey> = keys
        .into_iter()
        .filter(|key| may_sign_key_limits_update(key) && can_sign(key))
        .collect();
    let master = candidates
        .iter()
        .find(|key| key.security_level() == SecurityLevel::MASTER);
    let critical = candidates
        .iter()
        .find(|key| key.security_level() == SecurityLevel::CRITICAL);
    master.or(critical).copied()
}

/// Whether Platform accepts `key` as the signer of a key limits update: an
/// enabled MASTER authentication key, or an enabled CRITICAL one with no
/// limits and no contract bounds.
fn may_sign_key_limits_update(key: &IdentityPublicKey) -> bool {
    use crate::model::identity_key_usability::{KeyLookupOnly, KeyRequirements, SigningScope};
    KeyRequirements::new(
        Purpose::AUTHENTICATION,
        &[SecurityLevel::MASTER, SecurityLevel::CRITICAL],
        SigningScope::NonBatch,
    )
    .check(key, &KeyLookupOnly)
    .is_ok()
        && match key.security_level() {
            SecurityLevel::MASTER => true,
            SecurityLevel::CRITICAL => !key.has_limits() && key.contract_bounds().is_none(),
            _ => false,
        }
}

/// Merge a proved key without undoing a newer raise or permanent disable.
pub fn merge_proved_key(
    held: Option<&IdentityPublicKey>,
    mut proved: IdentityPublicKey,
) -> IdentityPublicKey {
    use dash_sdk::dpp::identity::identity_public_key::accessors::v0::IdentityPublicKeySettersV0;
    if let Some(held) = held.filter(|held| held.id() == proved.id() && held.data() == proved.data())
    {
        let budget = held.total_budget().max(proved.total_budget());
        let expiry = held.expires_at().max(proved.expires_at());
        if (budget, expiry) != (proved.total_budget(), proved.expires_at()) {
            proved = proved.with_limits(budget, expiry);
        }
        if let Some(disabled_at) = held.disabled_at().max(proved.disabled_at()) {
            proved.set_disabled_at(disabled_at);
        }
    }
    proved
}

/// Why the signer a key limits update was reviewed with cannot sign it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReviewedSignerUnusable {
    /// Another key of the identity can sign the update: the user must review
    /// it again with that signer.
    SignerChanged,
    /// No key of the identity that this device holds can sign the update.
    NoSigner,
}

/// The signer the user reviewed (`signing_key_id`), as `keys` (the identity
/// as Platform holds it now) has it — if Platform still accepts it as the
/// signer of a key limits update and `can_sign` holds. Never substitutes
/// another key: a different signer needs a fresh review.
pub fn reviewed_key_limits_signer(
    keys: &BTreeMap<KeyID, IdentityPublicKey>,
    signing_key_id: KeyID,
    can_sign: impl Fn(&IdentityPublicKey) -> bool,
) -> Result<&IdentityPublicKey, ReviewedSignerUnusable> {
    if let Some(key) = keys
        .get(&signing_key_id)
        .filter(|key| may_sign_key_limits_update(key) && can_sign(key))
    {
        return Ok(key);
    }
    match key_limits_update_signer(keys.values(), can_sign) {
        Some(_) => Err(ReviewedSignerUnusable::SignerChanged),
        None => Err(ReviewedSignerUnusable::NoSigner),
    }
}

/// Parse a whole number of days between 1 and [`MAX_KEY_VALIDITY_DAYS`].
pub fn parse_key_validity_days(input: &str) -> Result<u32, KeyLimitsError> {
    let days: u32 = input
        .trim()
        .parse()
        .map_err(|_| KeyLimitsError::DaysNotANumber)?;
    check_validity_days(days)
}

/// `days` when it is a validity of 1 to [`MAX_KEY_VALIDITY_DAYS`] days.
fn check_validity_days(days: u32) -> Result<u32, KeyLimitsError> {
    match days {
        0 => Err(KeyLimitsError::ZeroDays),
        days if days > MAX_KEY_VALIDITY_DAYS => Err(KeyLimitsError::TooManyDays {
            max: MAX_KEY_VALIDITY_DAYS,
        }),
        days => Ok(days),
    }
}

fn days_after(from_ms: TimestampMillis, days: u32) -> Result<TimestampMillis, KeyLimitsError> {
    u64::from(days)
        .checked_mul(DAY_MS)
        .and_then(|span| from_ms.checked_add(span))
        .ok_or(KeyLimitsError::ExpiryOverflow)
}

/// `key` carrying `total_budget` and `expires_at`. A key with neither is a
/// version 0 key: protocol 13 decodes only version 0 keys, and upstream's
/// `IdentityPublicKey::with_limits` makes a version 1 key even when both are
/// `None`, which an identity update then sends as is.
pub fn key_with_limits(
    key: IdentityPublicKey,
    total_budget: Option<Credits>,
    expires_at: Option<TimestampMillis>,
) -> IdentityPublicKey {
    match (key, total_budget, expires_at) {
        (
            IdentityPublicKey::V1(IdentityPublicKeyV1 {
                id,
                purpose,
                security_level,
                contract_bounds,
                key_type,
                read_only,
                data,
                disabled_at,
                total_budget: _,
                expires_at: _,
            }),
            None,
            None,
        ) => IdentityPublicKeyV0 {
            id,
            purpose,
            security_level,
            contract_bounds,
            key_type,
            read_only,
            data,
            disabled_at,
        }
        .into(),
        (key @ IdentityPublicKey::V0(_), None, None) => key,
        (key, total_budget, expires_at) => key.with_limits(total_budget, expires_at),
    }
}

/// The limits for a new key: `total_budget` credits, and an expiry
/// `validity_days` after `now_ms`. `(None, None)` means no limits.
pub fn new_key_limits(
    purpose: Purpose,
    security_level: SecurityLevel,
    total_budget: Option<Credits>,
    validity_days: Option<u32>,
    now_ms: TimestampMillis,
) -> Result<(Option<Credits>, Option<TimestampMillis>), KeyLimitsError> {
    if total_budget.is_none() && validity_days.is_none() {
        return Ok((None, None));
    }
    if !limits_allowed(purpose, security_level) {
        return Err(KeyLimitsError::NotAllowedForKey {
            purpose,
            security_level,
        });
    }
    if total_budget == Some(0) {
        return Err(KeyLimitsError::ZeroBudget);
    }
    let expires_at = validity_days
        .map(|days| days_after(now_ms, check_validity_days(days)?))
        .transpose()?;
    Ok((total_budget, expires_at))
}

/// The absolute limits to request for raising `key`'s: `add_budget` credits
/// more in total, and an expiry `extend_days` later — counted from the
/// current expiry, or from `now_ms` when the key has already expired.
pub fn raised_key_limits(
    key: &IdentityPublicKey,
    add_budget: Option<Credits>,
    extend_days: Option<u32>,
    now_ms: TimestampMillis,
) -> Result<(Option<Credits>, Option<TimestampMillis>), KeyLimitsError> {
    if key.disabled_at().is_some() {
        return Err(KeyLimitsError::KeyDisabled);
    }
    if add_budget.is_none() && extend_days.is_none() {
        return Err(KeyLimitsError::NothingToRaise);
    }

    let total_budget = add_budget
        .map(|amount| {
            let current = key.total_budget().ok_or(KeyLimitsError::NoBudgetToRaise)?;
            if amount == 0 {
                return Err(KeyLimitsError::ZeroBudget);
            }
            current
                .checked_add(amount)
                .ok_or(KeyLimitsError::BudgetOverflow)
        })
        .transpose()?;

    let expires_at = extend_days
        .map(|days| {
            let current = key.expires_at().ok_or(KeyLimitsError::NoExpiryToExtend)?;
            days_after(current.max(now_ms), check_validity_days(days)?)
        })
        .transpose()?;

    // After the update the key must be usable: the expiry it will have is
    // the new one, or the current one when it is not extended.
    if let Some(expiry_after) = expires_at.or(key.expires_at())
        && expiry_after <= now_ms
    {
        return Err(KeyLimitsError::StillExpired);
    }

    Ok((total_budget, expires_at))
}

/// A limits raise the user reviewed: the key's limits as shown, the
/// absolute limits to set, and the key that signs the change. It is sent as
/// is, never recomputed: if the key's limits moved meanwhile, the raise is
/// refused and quoted again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeyLimitsRaise {
    pub key_id: KeyID,
    pub seen_total_budget: Option<Credits>,
    pub seen_expires_at: Option<TimestampMillis>,
    /// The new total budget, `None` to leave it.
    pub total_budget: Option<Credits>,
    /// The new expiry, `None` to leave it.
    pub expires_at: Option<TimestampMillis>,
    pub signing_key_id: KeyID,
}

impl KeyLimitsRaise {
    /// Quote a raise of `key` by `add_budget` credits and/or `extend_days`
    /// days (see [`raised_key_limits`]), signed by `signing_key_id`.
    pub fn quote(
        key: &IdentityPublicKey,
        add_budget: Option<Credits>,
        extend_days: Option<u32>,
        signing_key_id: KeyID,
        now_ms: TimestampMillis,
    ) -> Result<Self, KeyLimitsError> {
        let (total_budget, expires_at) = raised_key_limits(key, add_budget, extend_days, now_ms)?;
        Ok(Self {
            key_id: key.id(),
            seen_total_budget: key.total_budget(),
            seen_expires_at: key.expires_at(),
            total_budget,
            expires_at,
            signing_key_id,
        })
    }

    /// Check the raise against `live`, the key as Platform holds it now: its
    /// limits must still be the ones reviewed, and the key must still be
    /// usable after the change.
    pub fn check_against(
        &self,
        live: &IdentityPublicKey,
        now_ms: TimestampMillis,
    ) -> Result<(), KeyLimitsError> {
        if live.disabled_at().is_some() {
            return Err(KeyLimitsError::KeyDisabled);
        }
        if live.total_budget() != self.seen_total_budget
            || live.expires_at() != self.seen_expires_at
        {
            return Err(KeyLimitsError::LimitsChanged);
        }
        if self.total_budget.is_none() && self.expires_at.is_none() {
            return Err(KeyLimitsError::NothingToRaise);
        }
        // Only a raise is signed, whoever built it: an existing limit grows,
        // and no limit is added to a key that has none.
        if let Some(total_budget) = self.total_budget {
            match live.total_budget() {
                None => return Err(KeyLimitsError::NoBudgetToRaise),
                Some(current) if total_budget <= current => {
                    return Err(KeyLimitsError::NotARaise);
                }
                Some(_) => {}
            }
        }
        if let Some(expires_at) = self.expires_at {
            match live.expires_at() {
                None => return Err(KeyLimitsError::NoExpiryToExtend),
                Some(current) if expires_at <= current => return Err(KeyLimitsError::NotARaise),
                Some(_) => {}
            }
        }
        if let Some(expiry_after) = self.expires_at.or(self.seen_expires_at)
            && expiry_after <= now_ms
        {
            return Err(KeyLimitsError::StillExpired);
        }
        Ok(())
    }
}

/// Parse requested bounds without silently broadening the key's authority.
pub fn parse_contract_bounds(
    enabled: bool,
    contract_id: &str,
    document_type: &str,
) -> Result<
    Option<dash_sdk::dpp::identity::identity_public_key::contract_bounds::ContractBounds>,
    InvalidContractBounds,
> {
    use dash_sdk::dpp::identity::identity_public_key::contract_bounds::ContractBounds;
    use dash_sdk::dpp::platform_value::string_encoding::Encoding;
    use dash_sdk::dpp::prelude::Identifier;
    if !enabled {
        return Ok(None);
    }
    let id = Identifier::from_string(contract_id, Encoding::Base58)
        .map_err(|_| InvalidContractBounds::ContractId)?;
    Ok(Some(if document_type.is_empty() {
        ContractBounds::SingleContract { id }
    } else {
        validate_bound_document_type(document_type)?;
        ContractBounds::SingleContractDocumentType {
            id,
            document_type_name: document_type.to_owned(),
        }
    }))
}

/// Why a requested contract restriction cannot be parsed.
#[derive(Debug, Error)]
pub enum InvalidContractBounds {
    #[error("{CONTRACT_ID_INVALID}")]
    ContractId,
    #[error(transparent)]
    DocumentType(#[from] InvalidBoundDocumentType),
}

/// A document restriction must name a valid Platform document type.
#[derive(Debug, Error)]
#[error("{DOCUMENT_TYPE_INVALID}")]
pub struct InvalidBoundDocumentType;

const CONTRACT_ID_INVALID: &str =
    "The contract ID is not valid. Enter a valid contract ID and try again.";
const DOCUMENT_TYPE_INVALID: &str =
    "The document type is not valid. Enter 1 to 64 letters, digits, underscores or hyphens.";

impl InvalidContractBounds {
    /// The user-facing reason, for callers that need a `&'static str`.
    pub fn reason(&self) -> &'static str {
        match self {
            Self::ContractId => CONTRACT_ID_INVALID,
            Self::DocumentType(_) => DOCUMENT_TYPE_INVALID,
        }
    }
}

/// Validate the document name without consulting network or application state.
pub fn validate_bound_document_type(name: &str) -> Result<(), InvalidBoundDocumentType> {
    if name.is_empty()
        || name.len() > 64
        || !name
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || c == b'_' || c == b'-')
    {
        return Err(InvalidBoundDocumentType);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use dash_sdk::dpp::identity::KeyType;

    const NOW: u64 = 1_758_000_000_000;

    fn key(total_budget: Option<Credits>, expires_at: Option<u64>) -> IdentityPublicKey {
        IdentityPublicKey::from(IdentityPublicKeyV0 {
            id: 3,
            purpose: Purpose::AUTHENTICATION,
            security_level: SecurityLevel::HIGH,
            contract_bounds: None,
            key_type: KeyType::ECDSA_SECP256K1,
            read_only: false,
            data: vec![2; 33].into(),
            disabled_at: None,
        })
        .with_limits(total_budget, expires_at)
    }

    /// Regression: a wallet key added without limits was built as a version 1
    /// key, which a protocol 13 network cannot decode.
    #[test]
    fn a_key_without_limits_is_a_version_0_key() {
        assert!(matches!(
            key_with_limits(key(None, None), None, None),
            IdentityPublicKey::V0(_)
        ));
        let limited = key(Some(5), None);
        assert!(matches!(limited, IdentityPublicKey::V1(_)));
        assert!(matches!(
            key_with_limits(limited, None, None),
            IdentityPublicKey::V0(_)
        ));
        let with_limits = key_with_limits(key(None, None), Some(5), Some(NOW));
        assert_eq!(with_limits.total_budget(), Some(5));
        assert_eq!(with_limits.expires_at(), Some(NOW));
    }

    /// A contract-bound key keeps its bounds through `key_with_limits`: a
    /// bound key without limits is a version 0 key, which protocol 13
    /// decodes, and a bound key with limits is a version 1 key.
    #[test]
    fn a_bound_key_keeps_its_bounds_with_or_without_limits() {
        use dash_sdk::dpp::identity::identity_public_key::contract_bounds::ContractBounds;
        use dash_sdk::platform::Identifier;
        let bounds = ContractBounds::SingleContract {
            id: Identifier::from([4; 32]),
        };
        let IdentityPublicKey::V0(mut v0) = key_with_limits(key(None, None), None, None) else {
            unreachable!("a key without limits is a version 0 key");
        };
        v0.contract_bounds = Some(bounds.clone());
        let bound = IdentityPublicKey::V0(v0);

        let plain = key_with_limits(bound.clone(), None, None);
        assert!(matches!(plain, IdentityPublicKey::V0(_)));
        assert_eq!(plain.contract_bounds(), Some(&bounds));

        let limited = key_with_limits(bound, Some(5), None);
        assert!(matches!(limited, IdentityPublicKey::V1(_)));
        assert_eq!(limited.contract_bounds(), Some(&bounds));

        let unlimited_again = key_with_limits(limited, None, None);
        assert!(matches!(unlimited_again, IdentityPublicKey::V0(_)));
        assert_eq!(unlimited_again.contract_bounds(), Some(&bounds));
    }

    #[test]
    fn limits_are_only_for_authentication_keys_below_master() {
        assert!(limits_allowed(
            Purpose::AUTHENTICATION,
            SecurityLevel::CRITICAL
        ));
        assert!(limits_allowed(
            Purpose::AUTHENTICATION,
            SecurityLevel::MEDIUM
        ));
        assert!(!limits_allowed(
            Purpose::AUTHENTICATION,
            SecurityLevel::MASTER
        ));
        assert!(!limits_allowed(Purpose::TRANSFER, SecurityLevel::CRITICAL));
        assert!(!limits_allowed(Purpose::ENCRYPTION, SecurityLevel::MEDIUM));
    }

    #[test]
    fn authentication_keys_are_bound_only_where_the_network_admits_it() {
        assert!(contract_bounds_allowed(
            Purpose::ENCRYPTION,
            SecurityLevel::MEDIUM,
            false
        ));
        assert!(!contract_bounds_allowed(
            Purpose::AUTHENTICATION,
            SecurityLevel::HIGH,
            false
        ));
        assert!(contract_bounds_allowed(
            Purpose::AUTHENTICATION,
            SecurityLevel::HIGH,
            true
        ));
        assert!(!contract_bounds_allowed(
            Purpose::AUTHENTICATION,
            SecurityLevel::MASTER,
            true
        ));
        assert!(!contract_bounds_allowed(
            Purpose::TRANSFER,
            SecurityLevel::CRITICAL,
            true
        ));
    }

    #[test]
    fn a_new_key_without_limits_needs_no_checks() {
        assert_eq!(
            new_key_limits(Purpose::TRANSFER, SecurityLevel::CRITICAL, None, None, NOW),
            Ok((None, None))
        );
    }

    #[test]
    fn a_new_key_gets_its_budget_and_an_expiry_counted_from_now() {
        assert_eq!(
            new_key_limits(
                Purpose::AUTHENTICATION,
                SecurityLevel::HIGH,
                Some(500),
                Some(30),
                NOW
            ),
            Ok((Some(500), Some(NOW + 30 * DAY_MS)))
        );
    }

    #[test]
    fn a_new_key_refuses_limits_platform_would_refuse() {
        assert!(matches!(
            new_key_limits(
                Purpose::AUTHENTICATION,
                SecurityLevel::MASTER,
                Some(1),
                None,
                NOW
            ),
            Err(KeyLimitsError::NotAllowedForKey { .. })
        ));
        assert!(matches!(
            new_key_limits(
                Purpose::TRANSFER,
                SecurityLevel::CRITICAL,
                None,
                Some(1),
                NOW
            ),
            Err(KeyLimitsError::NotAllowedForKey { .. })
        ));
        assert_eq!(
            new_key_limits(
                Purpose::AUTHENTICATION,
                SecurityLevel::HIGH,
                Some(0),
                None,
                NOW
            ),
            Err(KeyLimitsError::ZeroBudget)
        );
        assert_eq!(
            new_key_limits(
                Purpose::AUTHENTICATION,
                SecurityLevel::HIGH,
                None,
                Some(0),
                NOW
            ),
            Err(KeyLimitsError::ZeroDays)
        );
    }

    #[test]
    fn validity_days_parse_within_bounds() {
        assert_eq!(parse_key_validity_days(" 30 "), Ok(30));
        assert_eq!(parse_key_validity_days("0"), Err(KeyLimitsError::ZeroDays));
        assert_eq!(
            parse_key_validity_days("thirty"),
            Err(KeyLimitsError::DaysNotANumber)
        );
        assert_eq!(
            parse_key_validity_days("-1"),
            Err(KeyLimitsError::DaysNotANumber)
        );
        assert_eq!(
            parse_key_validity_days(&(MAX_KEY_VALIDITY_DAYS + 1).to_string()),
            Err(KeyLimitsError::TooManyDays {
                max: MAX_KEY_VALIDITY_DAYS
            })
        );
    }

    #[test]
    fn a_top_up_adds_to_the_total_budget() {
        assert_eq!(
            raised_key_limits(&key(Some(1_000), None), Some(500), None, NOW),
            Ok((Some(1_500), None))
        );
    }

    #[test]
    fn an_extension_counts_from_the_current_expiry_while_the_key_is_valid() {
        let expires = NOW + DAY_MS;
        assert_eq!(
            raised_key_limits(&key(None, Some(expires)), None, Some(10), NOW),
            Ok((None, Some(expires + 10 * DAY_MS)))
        );
    }

    #[test]
    fn an_expired_key_is_extended_from_now_and_revived() {
        assert_eq!(
            raised_key_limits(&key(None, Some(NOW - DAY_MS)), None, Some(10), NOW),
            Ok((None, Some(NOW + 10 * DAY_MS)))
        );
    }

    #[test]
    fn an_expired_key_cannot_only_be_topped_up() {
        assert_eq!(
            raised_key_limits(&key(Some(1_000), Some(NOW)), Some(500), None, NOW),
            Err(KeyLimitsError::StillExpired)
        );
    }

    #[test]
    fn limits_are_raised_never_added() {
        let unlimited = key(None, None);
        assert_eq!(
            raised_key_limits(&unlimited, Some(1), None, NOW),
            Err(KeyLimitsError::NoBudgetToRaise)
        );
        assert_eq!(
            raised_key_limits(&unlimited, None, Some(1), NOW),
            Err(KeyLimitsError::NoExpiryToExtend)
        );
        assert_eq!(
            raised_key_limits(&key(Some(1), None), None, None, NOW),
            Err(KeyLimitsError::NothingToRaise)
        );
        assert_eq!(
            raised_key_limits(&key(Some(1), None), Some(0), None, NOW),
            Err(KeyLimitsError::ZeroBudget)
        );
        assert_eq!(
            raised_key_limits(&key(Some(u64::MAX), None), Some(1), None, NOW),
            Err(KeyLimitsError::BudgetOverflow)
        );
    }

    fn signer_key(id: u32, security_level: SecurityLevel) -> IdentityPublicKey {
        let mut key = key(None, None);
        use dash_sdk::dpp::identity::identity_public_key::accessors::v0::IdentityPublicKeySettersV0;
        key.set_id(id);
        key.set_security_level(security_level);
        key
    }

    #[test]
    fn the_update_is_signed_by_master_first_then_an_unlimited_critical_key() {
        let master = signer_key(0, SecurityLevel::MASTER);
        let critical = signer_key(1, SecurityLevel::CRITICAL);
        let limited_critical = signer_key(2, SecurityLevel::CRITICAL).with_limits(Some(5), None);
        let keys = [limited_critical.clone(), critical.clone(), master.clone()];

        let picked = key_limits_update_signer(keys.iter(), |_| true);
        assert_eq!(picked.map(|k| k.id()), Some(0));

        let picked = key_limits_update_signer(keys.iter(), |k| k.id() != 0);
        assert_eq!(picked.map(|k| k.id()), Some(1), "an unlimited CRITICAL key");

        let picked = key_limits_update_signer([&limited_critical], |_| true);
        assert_eq!(picked, None, "a key with limits may not sign the update");
    }

    #[test]
    fn the_reviewed_signer_is_kept_while_platform_still_accepts_it() {
        let master = signer_key(0, SecurityLevel::MASTER);
        let critical = signer_key(3, SecurityLevel::CRITICAL);
        let keys: BTreeMap<KeyID, IdentityPublicKey> =
            [(0, master.clone()), (3, critical.clone())].into();

        // Reviewed with the CRITICAL key while MASTER is also usable: the
        // reviewed signer is still valid, so it signs (not the first pick).
        let signer = reviewed_key_limits_signer(&keys, 3, |_| true);
        assert_eq!(signer.map(|k| k.id()), Ok(3));

        // Reviewed with MASTER, now disabled on Platform, CRITICAL usable:
        // never re-picked silently.
        use dash_sdk::dpp::identity::identity_public_key::accessors::v0::IdentityPublicKeySettersV0;
        let mut disabled_master = master.clone();
        disabled_master.set_disabled_at(1);
        let keys: BTreeMap<KeyID, IdentityPublicKey> =
            [(0, disabled_master), (3, critical.clone())].into();
        assert_eq!(
            reviewed_key_limits_signer(&keys, 0, |_| true),
            Err(ReviewedSignerUnusable::SignerChanged)
        );

        // Nothing this device holds can sign.
        assert_eq!(
            reviewed_key_limits_signer(&keys, 0, |k| k.id() != 3),
            Err(ReviewedSignerUnusable::NoSigner)
        );

        // A CRITICAL signer that gained limits is no longer accepted.
        let keys: BTreeMap<KeyID, IdentityPublicKey> =
            [(0, master), (3, critical.with_limits(Some(5), None))].into();
        assert_eq!(
            reviewed_key_limits_signer(&keys, 3, |_| true),
            Err(ReviewedSignerUnusable::SignerChanged)
        );
    }

    #[test]
    fn a_new_key_with_limits_is_checked_like_platform_does() {
        assert_eq!(validate_key_limits(&key(None, None), NOW), Ok(()));
        assert_eq!(
            validate_key_limits(&key(Some(1), Some(NOW + 1)), NOW),
            Ok(())
        );
        assert_eq!(
            validate_key_limits(&key(Some(0), None), NOW),
            Err(KeyLimitsError::ZeroBudget)
        );
        assert_eq!(
            validate_key_limits(&key(None, Some(NOW)), NOW),
            Err(KeyLimitsError::ExpiryNotInFuture)
        );
        assert!(matches!(
            validate_key_limits(
                &signer_key(0, SecurityLevel::MASTER).with_limits(Some(1), None),
                NOW
            ),
            Err(KeyLimitsError::NotAllowedForKey { .. })
        ));
    }

    /// The backend refuses an expiry further away than the form allows, so a
    /// caller other than the form cannot set one centuries away.
    #[test]
    fn a_new_key_expiring_beyond_the_longest_validity_is_refused() {
        let longest = NOW + u64::from(MAX_KEY_VALIDITY_DAYS) * DAY_MS;
        assert_eq!(validate_key_limits(&key(None, Some(longest)), NOW), Ok(()));
        assert_eq!(
            validate_key_limits(&key(None, Some(longest + 1)), NOW),
            Err(KeyLimitsError::TooManyDays {
                max: MAX_KEY_VALIDITY_DAYS
            })
        );
    }

    #[test]
    fn a_reviewed_raise_is_sent_only_while_the_limits_are_unchanged() {
        let seen = key(Some(1_000), Some(NOW + DAY_MS));
        let raise = KeyLimitsRaise::quote(&seen, Some(500), Some(10), 0, NOW).expect("quotes");
        assert_eq!(raise.total_budget, Some(1_500));
        assert_eq!(raise.expires_at, Some(NOW + 11 * DAY_MS));
        assert_eq!(raise.check_against(&seen, NOW), Ok(()));

        let raised_elsewhere = key(Some(5_000), Some(NOW + DAY_MS));
        assert_eq!(
            raise.check_against(&raised_elsewhere, NOW),
            Err(KeyLimitsError::LimitsChanged)
        );
    }

    /// Regression: the raise's fields are public and `check_against`, the
    /// last check before signing, only compared freshness. A lowered budget
    /// or a limit the key never had passed and would have been signed.
    #[test]
    fn a_raise_that_lowers_or_adds_a_limit_is_refused_before_signing() {
        let seen = key(Some(1_000), Some(NOW + DAY_MS));
        let raise = KeyLimitsRaise::quote(&seen, Some(500), Some(10), 0, NOW).expect("quotes");
        let lowered_budget = KeyLimitsRaise {
            total_budget: Some(500),
            ..raise
        };
        let shortened_expiry = KeyLimitsRaise {
            expires_at: Some(NOW + DAY_MS / 2),
            ..raise
        };
        for lowered in [lowered_budget, shortened_expiry] {
            assert_eq!(
                lowered.check_against(&seen, NOW),
                Err(KeyLimitsError::NotARaise),
                "{lowered:?}"
            );
        }

        let unlimited = key(None, None);
        let added = KeyLimitsRaise {
            key_id: 3,
            seen_total_budget: None,
            seen_expires_at: None,
            total_budget: Some(5_000),
            expires_at: None,
            signing_key_id: 0,
        };
        assert_eq!(
            added.check_against(&unlimited, NOW),
            Err(KeyLimitsError::NoBudgetToRaise)
        );
        let added_expiry = KeyLimitsRaise {
            total_budget: None,
            expires_at: Some(NOW + DAY_MS),
            ..added
        };
        assert_eq!(
            added_expiry.check_against(&unlimited, NOW),
            Err(KeyLimitsError::NoExpiryToExtend)
        );
    }

    #[test]
    fn a_reviewed_top_up_is_refused_once_the_key_has_expired() {
        let seen = key(Some(1_000), Some(NOW + DAY_MS));
        let raise = KeyLimitsRaise::quote(&seen, Some(500), None, 0, NOW).expect("quotes");
        assert_eq!(
            raise.check_against(&seen, NOW + 2 * DAY_MS),
            Err(KeyLimitsError::StillExpired)
        );
    }

    #[test]
    fn a_disabled_key_is_left_alone() {
        use dash_sdk::dpp::identity::identity_public_key::accessors::v0::IdentityPublicKeySettersV0;
        let mut disabled = key(Some(1_000), None);
        disabled.set_disabled_at(NOW);
        assert_eq!(
            raised_key_limits(&disabled, Some(1), None, NOW),
            Err(KeyLimitsError::KeyDisabled)
        );
    }

    #[test]
    fn review_1120_signer_rejects_eddsa_and_keeps_reviewed_eligible_key() {
        use dash_sdk::dpp::identity::identity_public_key::accessors::v0::IdentityPublicKeySettersV0;
        let mut eddsa = signer_key(0, SecurityLevel::CRITICAL);
        eddsa.set_key_type(KeyType::EDDSA_25519_HASH160);
        let ecdsa = signer_key(1, SecurityLevel::CRITICAL);
        let keys = BTreeMap::from([(0, eddsa), (1, ecdsa)]);
        assert_eq!(
            key_limits_update_signer(keys.values(), |_| true).map(|k| k.id()),
            Some(1)
        );
        assert_eq!(
            reviewed_key_limits_signer(&keys, 0, |_| true),
            Err(ReviewedSignerUnusable::SignerChanged)
        );
        assert_eq!(
            reviewed_key_limits_signer(&keys, 1, |_| true).map(|k| k.id()),
            Ok(1)
        );
    }
    #[test]
    fn bound_document_format_matches_platform_names() {
        for name in ["a", "Domain_1-test", &"x".repeat(64)] {
            assert!(validate_bound_document_type(name).is_ok(), "{name}");
        }
        for name in ["", "a.b", "bad name", "é", &"x".repeat(65)] {
            assert!(validate_bound_document_type(name).is_err(), "{name}");
        }
    }

    #[test]
    fn bound_parser_preserves_whole_contract_and_rejects_malformed_document() {
        use dash_sdk::dpp::identity::identity_public_key::contract_bounds::ContractBounds;
        let id = dash_sdk::platform::Identifier::random()
            .to_string(dash_sdk::dpp::platform_value::string_encoding::Encoding::Base58);
        assert!(matches!(
            parse_contract_bounds(true, &id, ""),
            Ok(Some(ContractBounds::SingleContract { .. }))
        ));
        assert!(matches!(
            parse_contract_bounds(true, &id, "bad name"),
            Err(InvalidContractBounds::DocumentType(_))
        ));
        assert!(
            parse_contract_bounds(false, "", "bad name")
                .unwrap()
                .is_none()
        );
    }
}
