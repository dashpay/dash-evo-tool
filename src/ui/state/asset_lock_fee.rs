use crate::backend_task::error::TaskError;
use crate::backend_task::{BackendTask, BackendTaskSuccessResult, wallet::WalletTask};
use crate::context::AppContext;
use crate::model::wallet::WalletSeedHash;
use crate::wallet_backend::AssetLockInputState;
use std::time::{Duration, Instant};

/// A quote belongs to one amount and the wallet composition used to select its inputs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AssetLockFeeKey {
    seed_hash: WalletSeedHash,
    lock_amount_duffs: u64,
    inputs: AssetLockInputState,
    revision: u64,
}

impl AssetLockFeeKey {
    pub fn new(ctx: &AppContext, seed_hash: WalletSeedHash, lock_amount_duffs: u64) -> Self {
        let (_, inputs, revision) = ctx.asset_lock_probe_snapshot(&seed_hash);
        Self {
            seed_hash,
            lock_amount_duffs,
            inputs,
            revision,
        }
    }

    pub fn lock_amount_duffs(&self) -> u64 {
        self.lock_amount_duffs
    }
}

enum FeeStatus {
    Pending,
    Ready(u64),
    Failed,
    /// Refused while another transaction from the wallet is in progress.
    /// Retrying cannot help; the key moves once that transaction ends.
    Busy,
}

struct InFlight {
    seed_hash: WalletSeedHash,
    amount: u64,
    since: Instant,
}

struct FeeRequest {
    key: AssetLockFeeKey,
    status: FeeStatus,
}

/// One amount is editable per form. Keep only its latest request and discard late replies.
#[derive(Default)]
pub struct AssetLockFeeCache {
    current: Option<FeeRequest>,
    in_flight: Option<InFlight>,
    request_id: u64,
}

impl AssetLockFeeCache {
    pub fn invalidate(&mut self) {
        self.current = None;
    }

    pub fn ensure_requested(&mut self, key: Option<AssetLockFeeKey>) -> Option<BackendTask> {
        if self.current.as_ref().map(|r| &r.key) != key.as_ref() {
            self.current = None;
        }
        if let Some(flight) = &self.in_flight {
            if flight.since.elapsed() < Duration::from_secs(15) {
                return None;
            }
            self.in_flight = None;
            if let Some(request) = &mut self.current {
                request.status = FeeStatus::Failed;
            }
        }
        let key = key?;
        if self.current.is_some() {
            return None;
        }
        let request_id = self.request_id.checked_add(1)?;
        self.request_id = request_id;
        let task = WalletTask::GetAssetLockFee {
            seed_hash: key.seed_hash,
            lock_amount_duffs: key.lock_amount_duffs,
            request_id,
        };
        self.in_flight = Some(InFlight {
            seed_hash: key.seed_hash,
            amount: key.lock_amount_duffs,
            since: Instant::now(),
        });
        self.current = Some(FeeRequest {
            key,
            status: FeeStatus::Pending,
        });
        Some(BackendTask::WalletTask(task))
    }

    pub fn get(&self, key: &AssetLockFeeKey) -> Option<u64> {
        let request = self.current.as_ref()?;
        if request.key == *key
            && let FeeStatus::Ready(fee) = request.status
        {
            Some(fee)
        } else {
            None
        }
    }

    pub fn is_failed(&self, key: &AssetLockFeeKey) -> bool {
        self.current.as_ref().is_some_and(|request| {
            request.key == *key && matches!(request.status, FeeStatus::Failed)
        })
    }

    pub fn is_busy(&self, key: &AssetLockFeeKey) -> bool {
        self.current
            .as_ref()
            .is_some_and(|request| request.key == *key && matches!(request.status, FeeStatus::Busy))
    }

    fn pending(
        &mut self,
        seed_hash: WalletSeedHash,
        amount: u64,
        id: u64,
    ) -> Option<&mut FeeRequest> {
        let flight = self.in_flight.as_ref()?;
        if (self.request_id, flight.seed_hash, flight.amount) != (id, seed_hash, amount) {
            return None;
        }
        self.in_flight = None;
        self.current
            .as_mut()
            .filter(|request| matches!(request.status, FeeStatus::Pending))
    }

    pub fn store(&mut self, result: &BackendTaskSuccessResult) -> bool {
        let BackendTaskSuccessResult::AssetLockFee {
            seed_hash,
            lock_amount_duffs,
            request_id,
            fee_duffs,
            observed_inputs,
        } = result
        else {
            return false;
        };
        if let Some(request) = self.pending(*seed_hash, *lock_amount_duffs, *request_id) {
            request.status = if request.key.inputs == *observed_inputs {
                FeeStatus::Ready(*fee_duffs)
            } else {
                FeeStatus::Failed
            };
        }
        true
    }

    #[cfg(test)]
    pub(crate) fn seed(&mut self, key: AssetLockFeeKey, fee_duffs: u64) {
        self.invalidate();
        self.in_flight = None;
        self.ensure_requested(Some(key.clone()))
            .expect("quote requested");
        self.store(&BackendTaskSuccessResult::AssetLockFee {
            seed_hash: key.seed_hash,
            lock_amount_duffs: key.lock_amount_duffs,
            request_id: self.request_id,
            fee_duffs,
            observed_inputs: key.inputs,
        });
    }

    pub fn fail(
        &mut self,
        seed_hash: WalletSeedHash,
        amount: u64,
        request_id: u64,
        error: &TaskError,
    ) {
        if let Some(request) = self.pending(seed_hash, amount, request_id) {
            request.status = if matches!(error, TaskError::SpendInProgress) {
                FeeStatus::Busy
            } else {
                FeeStatus::Failed
            };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expired_fee_check_releases_the_latest_amount_and_ignores_the_late_result() {
        let key = AssetLockFeeKey {
            seed_hash: [1; 32],
            lock_amount_duffs: 10,
            inputs: AssetLockInputState::default(),
            revision: 1,
        };
        let next = AssetLockFeeKey {
            lock_amount_duffs: 20,
            ..key.clone()
        };
        let mut quotes = AssetLockFeeCache::default();
        quotes
            .ensure_requested(Some(key.clone()))
            .expect("first fee task");
        assert!(quotes.ensure_requested(Some(next.clone())).is_none());
        quotes.in_flight.as_mut().expect("pending").since =
            Instant::now() - Duration::from_secs(16);
        quotes
            .ensure_requested(Some(next.clone()))
            .expect("replace timed-out request");
        quotes.fail(
            key.seed_hash,
            key.lock_amount_duffs,
            1,
            &TaskError::AssetLockFeeQuoteTimedOut,
        );
        assert!(quotes.ensure_requested(Some(next.clone())).is_none());
        assert!(!quotes.is_failed(&next));
        quotes.fail(
            next.seed_hash,
            next.lock_amount_duffs,
            2,
            &TaskError::AssetLockFeeQuoteTimedOut,
        );
        assert!(quotes.is_failed(&next));
    }

    #[test]
    fn fast_amount_edits_only_dispatch_the_latest_after_the_first_request_finishes() {
        let key = |amount| AssetLockFeeKey {
            seed_hash: [1; 32],
            lock_amount_duffs: amount,
            inputs: AssetLockInputState::default(),
            revision: 1,
        };
        let mut quotes = AssetLockFeeCache::default();
        let a = key(1);
        let b = key(2);
        let c = key(3);
        assert!(quotes.ensure_requested(Some(a.clone())).is_some());
        assert!(quotes.ensure_requested(Some(b)).is_none());
        assert!(quotes.ensure_requested(Some(c.clone())).is_none());
        quotes.store(&BackendTaskSuccessResult::AssetLockFee {
            seed_hash: a.seed_hash,
            lock_amount_duffs: 1,
            request_id: 1,
            fee_duffs: 25_100,
            observed_inputs: a.inputs.clone(),
        });
        assert!(quotes.get(&a).is_none());
        assert!(quotes.get(&c).is_none());
        assert!(matches!(
            quotes.ensure_requested(Some(c.clone())),
            Some(BackendTask::WalletTask(WalletTask::GetAssetLockFee {
                lock_amount_duffs: 3,
                request_id: 2,
                ..
            }))
        ));
        assert!(quotes.ensure_requested(Some(c)).is_none());
    }

    /// A wallet busy with another transaction refuses the fee check. The
    /// refusal is kept as the reason, not as a failure to retry, and the
    /// same inputs are not asked again; once the transaction ends, the
    /// inputs move and the fee is checked again.
    #[test]
    fn a_busy_wallet_keeps_its_reason_until_its_inputs_move() {
        let key = AssetLockFeeKey {
            seed_hash: [1; 32],
            lock_amount_duffs: 10,
            inputs: AssetLockInputState::default().with_spend_key(1),
            revision: 1,
        };
        let mut quotes = AssetLockFeeCache::default();
        quotes
            .ensure_requested(Some(key.clone()))
            .expect("first fee task");
        quotes.fail(
            key.seed_hash,
            key.lock_amount_duffs,
            1,
            &TaskError::SpendInProgress,
        );
        assert!(quotes.is_busy(&key));
        assert!(!quotes.is_failed(&key), "nothing to retry while busy");
        assert!(quotes.get(&key).is_none());
        assert!(quotes.ensure_requested(Some(key.clone())).is_none());

        let after = AssetLockFeeKey {
            inputs: AssetLockInputState::default().with_spend_key(2),
            ..key
        };
        assert!(!quotes.is_busy(&after));
        quotes
            .ensure_requested(Some(after.clone()))
            .expect("checked again once the transaction ends");
        quotes.fail(
            after.seed_hash,
            after.lock_amount_duffs,
            2,
            &TaskError::AssetLockFeeQuoteTimedOut,
        );
        assert!(!quotes.is_busy(&after));
        assert!(quotes.is_failed(&after), "other refusals stay retryable");
    }
}
