use dash_sdk::dpp::dashcore::OutPoint;
use dash_sdk::dpp::key_wallet::wallet::managed_wallet_info::asset_lock_builder::AssetLockFundingType;
use platform_wallet::wallet::asset_lock::tracked::{AssetLockStatus, TrackedAssetLock};

#[derive(Clone, Debug)]
pub(crate) struct PendingShield {
    pub out_point: OutPoint,
    pub amount_duffs: u64,
    pub recipient: [u8; 43],
}

impl PendingShield {
    /// Resume the original credit output without constructing another lock.
    pub(crate) fn funding(&self) -> platform_wallet::wallet::asset_lock::AssetLockFunding {
        platform_wallet::wallet::asset_lock::AssetLockFunding::FromExistingAssetLock {
            out_point: self.out_point,
            consume_invitation_voucher: false,
        }
    }

    pub(crate) fn from_lock(unlocked: bool, lock: &TrackedAssetLock) -> Option<Self> {
        if !unlocked
            || lock.operation_id.is_some()
            || !matches!(
                lock.status,
                AssetLockStatus::Broadcast
                    | AssetLockStatus::InstantSendLocked
                    | AssetLockStatus::ChainLocked
                    | AssetLockStatus::RecoveredFromChain
            )
            || lock.funding_type != AssetLockFundingType::AssetLockShieldedAddressTopUp
        {
            return None;
        }
        Some(Self {
            out_point: lock.out_point,
            amount_duffs: lock.amount,
            recipient: lock.shielded_recipient?,
        })
    }

    pub(crate) fn can_resume(&self, current: &TrackedAssetLock) -> bool {
        current.shielded_recipient == Some(self.recipient)
            && current.funding_type == AssetLockFundingType::AssetLockShieldedAddressTopUp
            && matches!(
                current.status,
                AssetLockStatus::Broadcast
                    | AssetLockStatus::InstantSendLocked
                    | AssetLockStatus::ChainLocked
                    | AssetLockStatus::RecoveredFromChain
            )
    }

    /// Whether a successful read of the wallet's tracked locks shows this
    /// transfer can never be finished: the wallet recorded its own accepted
    /// spend of the lock (`Consumed`), or no longer tracks the lock. A lock
    /// Platform only reported as spent is still open (`RecoveredFromChain`).
    pub(crate) fn is_settled_in(&self, locks: &[TrackedAssetLock]) -> bool {
        locks
            .iter()
            .find(|lock| lock.out_point == self.out_point)
            .is_none_or(|lock| lock.status.is_consumed())
    }

    pub(crate) fn banner_text(&self, fee_duffs: Option<u64>) -> String {
        use crate::model::fee_estimation::{format_duffs_as_dash, pending_shield_net_duffs};
        let amount = format_duffs_as_dash(self.amount_duffs);
        let out_point = self.out_point;
        match fee_duffs {
            Some(fee) => {
                let net = format_duffs_as_dash(pending_shield_net_duffs(self.amount_duffs, fee));
                let fee = format_duffs_as_dash(fee);
                format!(
                    "Finish shielding about {net} from the locked {amount}. The Platform fee is about {fee}, deducted from the locked amount. This transfer is {out_point}."
                )
            }
            None => format!(
                "Finish shielding from the locked {amount}. The Platform fee is deducted from the locked amount. This transfer is {out_point}."
            ),
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use dash_sdk::dpp::dashcore::{
        Transaction, transaction::special_transaction::TransactionPayload,
    };

    fn pending_lock() -> TrackedAssetLock {
        TrackedAssetLock {
            operation_id: None,
            out_point: OutPoint::null(),
            transaction: Transaction {
                version: 3,
                lock_time: 0,
                input: vec![],
                output: vec![],
                special_transaction_payload: None::<TransactionPayload>,
            },
            account_index: 0,
            funding_type: AssetLockFundingType::AssetLockShieldedAddressTopUp,
            identity_index: 0,
            amount: 100_000_000,
            status: AssetLockStatus::Broadcast,
            proof: None,
            shielded_recipient: Some([0; 43]),
        }
    }

    #[test]
    fn pending_shield_finality_before_click_remains_recoverable() {
        let mut lock = pending_lock();
        let pending = PendingShield::from_lock(true, &lock).unwrap();
        lock.status = AssetLockStatus::RecoveredFromChain;
        assert!(pending.can_resume(&lock));
        lock.status = AssetLockStatus::Consumed;
        assert!(!pending.can_resume(&lock));
        assert!(PendingShield::from_lock(true, &lock).is_none());
        lock.status = AssetLockStatus::DrainCompleted;
        assert!(!pending.can_resume(&lock));
        assert!(PendingShield::from_lock(true, &lock).is_none());
    }

    #[test]
    fn pending_shield_settles_only_on_own_spend_record_or_untracked_lock() {
        let mut lock = pending_lock();
        let pending = PendingShield::from_lock(true, &lock).unwrap();
        for open in [
            AssetLockStatus::Broadcast,
            AssetLockStatus::InstantSendLocked,
            AssetLockStatus::ChainLocked,
            // What the wallet records after an unauthenticated "already consumed" report.
            AssetLockStatus::RecoveredFromChain,
        ] {
            lock.status = open.clone();
            assert!(
                !pending.is_settled_in(std::slice::from_ref(&lock)),
                "{open:?}"
            );
        }
        for settled in [AssetLockStatus::Consumed, AssetLockStatus::DrainCompleted] {
            lock.status = settled.clone();
            assert!(
                pending.is_settled_in(std::slice::from_ref(&lock)),
                "{settled:?}"
            );
        }
        assert!(pending.is_settled_in(&[]));
        let mut other = pending_lock();
        other.out_point.vout = 1;
        assert!(pending.is_settled_in(&[other]));
    }

    #[test]
    fn pending_shield_finality_before_unlock_remains_recoverable() {
        let mut lock = pending_lock();
        lock.status = AssetLockStatus::RecoveredFromChain;
        assert!(PendingShield::from_lock(false, &lock).is_none());
        assert!(PendingShield::from_lock(true, &lock).is_some());
    }

    #[test]
    fn pending_shield_funding_reuses_exact_credit_outpoint() {
        let mut lock = pending_lock();
        lock.out_point.vout = 7;
        let pending = PendingShield::from_lock(true, &lock).unwrap();
        assert!(
            matches!(pending.funding(), platform_wallet::wallet::asset_lock::AssetLockFunding::FromExistingAssetLock { out_point, consume_invitation_voucher: false } if out_point == lock.out_point)
        );
    }

    #[test]
    fn pending_shield_unknown_fee_version_uses_deduction_notice() {
        let mut version = dash_sdk::dpp::version::PlatformVersion::latest().clone();
        version.dpp.methods.compute_minimum_shielded_fee = 99;
        let fee = crate::model::fee_estimation::PlatformFeeEstimator::latest()
            .estimate_shield_from_core_fees_duffs(&version)
            .ok()
            .map(|fees| fees.0);
        assert!(fee.is_none());
        let pending = PendingShield::from_lock(true, &pending_lock()).unwrap();
        assert!(
            pending
                .banner_text(fee)
                .contains("The Platform fee is deducted from the locked amount.")
        );
    }

    #[test]
    fn pending_shield_requires_unlock_broadcast_type18_and_recipient() {
        let mut lock = pending_lock();
        assert!(PendingShield::from_lock(false, &lock).is_none());
        assert!(PendingShield::from_lock(true, &lock).is_some());
        lock.status = AssetLockStatus::Built;
        assert!(PendingShield::from_lock(true, &lock).is_none());
        lock.status = AssetLockStatus::Broadcast;
        lock.shielded_recipient = None;
        assert!(PendingShield::from_lock(true, &lock).is_none());
        lock.shielded_recipient = Some([0; 43]);
        for purpose in [
            AssetLockFundingType::IdentityRegistration,
            AssetLockFundingType::IdentityTopUp,
            AssetLockFundingType::IdentityTopUpNotBound,
            AssetLockFundingType::IdentityInvitation,
            AssetLockFundingType::AssetLockAddressTopUp,
        ] {
            lock.funding_type = purpose;
            assert!(PendingShield::from_lock(true, &lock).is_none());
        }
        lock.funding_type = AssetLockFundingType::AssetLockShieldedAddressTopUp;
        lock.operation_id = Some([1; 16]);
        assert!(PendingShield::from_lock(true, &lock).is_none());
    }

    #[test]
    fn pending_shield_banner_quotes_real_fee_and_has_fallback() {
        let lock = PendingShield::from_lock(true, &pending_lock()).unwrap();
        let version = dash_sdk::dpp::version::PlatformVersion::latest();
        let estimator = crate::model::fee_estimation::PlatformFeeEstimator::latest();
        let fee = estimator
            .estimate_shield_from_core_fees_duffs(version)
            .unwrap()
            .0;
        let text = lock.banner_text(Some(fee));
        assert!(text.contains("1 DASH"));
        assert!(text.contains(&format!(
            "about {}",
            crate::model::fee_estimation::format_duffs_as_dash(fee)
        )));
        let fallback = lock.banner_text(None);
        assert!(fallback.contains("1 DASH"));
        assert!(fallback.contains("deducted from the locked amount"));
    }
}
