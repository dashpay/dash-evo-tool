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
    Pending(Instant),
    Ready(u64),
    Failed,
}

struct FeeRequest {
    key: AssetLockFeeKey,
    status: FeeStatus,
}

/// One amount is editable per form. Keep only its latest request and discard late replies.
#[derive(Default)]
pub struct AssetLockFeeCache {
    current: Option<FeeRequest>,
    request_id: u64,
}

impl AssetLockFeeCache {
    pub fn invalidate(&mut self) {
        self.current = None;
    }

    pub fn ensure_requested(&mut self, key: Option<AssetLockFeeKey>) -> Option<BackendTask> {
        let Some(key) = key else {
            self.invalidate();
            return None;
        };
        if let Some(request) = &mut self.current
            && request.key == key
        {
            if let FeeStatus::Pending(start) = request.status
                && start.elapsed() >= Duration::from_secs(15)
            {
                request.status = FeeStatus::Failed;
            }
            return None;
        }
        let request_id = self.request_id.checked_add(1)?;
        self.request_id = request_id;
        let task = WalletTask::GetAssetLockFee {
            seed_hash: key.seed_hash,
            lock_amount_duffs: key.lock_amount_duffs,
            request_id,
        };
        self.current = Some(FeeRequest {
            key,
            status: FeeStatus::Pending(Instant::now()),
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

    fn pending(
        &mut self,
        seed_hash: WalletSeedHash,
        amount: u64,
        id: u64,
    ) -> Option<&mut FeeRequest> {
        self.current.as_mut().filter(|request| {
            self.request_id == id
                && request.key.seed_hash == seed_hash
                && request.key.lock_amount_duffs == amount
                && matches!(request.status, FeeStatus::Pending(_))
        })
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

    pub fn fail(&mut self, seed_hash: WalletSeedHash, amount: u64, request_id: u64) {
        if let Some(request) = self.pending(seed_hash, amount, request_id) {
            request.status = FeeStatus::Failed;
        }
    }
}
