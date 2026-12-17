/// A text field is outside its permitted character-count range.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("text contains {actual} characters; expected between {min} and {max}")]
pub struct TextLengthError {
    /// Actual character count.
    pub actual: usize,
    /// Minimum permitted character count.
    pub min: usize,
    /// Maximum permitted character count.
    pub max: usize,
}

pub(crate) fn validate_char_count(
    value: &str,
    min: usize,
    max: usize,
) -> Result<(), TextLengthError> {
    let actual = value.chars().count();
    if (min..=max).contains(&actual) {
        Ok(())
    } else {
        Err(TextLengthError { actual, min, max })
    }
}

/// A shielded withdrawal does not cover the protocol floor and Core fee.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("withdrawal requires at least {minimum} credits")]
pub struct ShieldedWithdrawalAmountError {
    pub minimum: u64,
}

/// The Core fee rate, in duffs per byte, DET's shielded withdrawals pay;
/// their minimum is priced at it.
pub const SHIELDED_WITHDRAWAL_CORE_FEE_PER_BYTE: u32 = 1;

/// The smallest reserved Core amount, in credits, a shielded withdrawal at
/// [`SHIELDED_WITHDRAWAL_CORE_FEE_PER_BYTE`] accepts.
pub fn shielded_withdrawal_min_credits(version: &dash_sdk::dpp::version::PlatformVersion) -> u64 {
    dash_sdk::dpp::withdrawal::min_withdrawal_amount_with_core_fee(
        SHIELDED_WITHDRAWAL_CORE_FEE_PER_BYTE,
        version,
    )
}

/// Check the reserved Core amount; the builder adds the Platform fee separately.
pub fn validate_shielded_withdrawal_amount(
    amount: u64,
    version: &dash_sdk::dpp::version::PlatformVersion,
) -> Result<(), ShieldedWithdrawalAmountError> {
    let minimum = shielded_withdrawal_min_credits(version);
    if amount < minimum {
        Err(ShieldedWithdrawalAmountError { minimum })
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod shielded_withdrawal_tests {
    #[test]
    fn permanent_shielded_withdrawal_minimum_boundary() {
        let version = dash_sdk::dpp::version::PlatformVersion::latest();
        let minimum = dash_sdk::dpp::withdrawal::min_withdrawal_amount_with_core_fee(
            super::SHIELDED_WITHDRAWAL_CORE_FEE_PER_BYTE,
            version,
        );
        assert!(super::validate_shielded_withdrawal_amount(minimum - 1, version).is_err());
        assert!(super::validate_shielded_withdrawal_amount(minimum, version).is_ok());
        assert!(super::validate_shielded_withdrawal_amount(minimum + 1, version).is_ok());
    }
}
