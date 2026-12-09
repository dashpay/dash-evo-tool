//! Payment and asset-lock operations on [`WalletBackend`] — the funds-signing
//! path.
//!
//! Every seed-bearing operation here opens a single just-in-time
//! [`SecretAccess`](super::SecretAccess) session so the HD seed is decrypted
//! once, borrowed by the [`DetSigner`] for signing, and zeroized when the
//! scope ends. `send_payment` builds and broadcasts a payment from the pooled
//! accounts; `create_asset_lock_proof` builds an asset lock whose credit
//! output DET spends itself and returns its one-time key, and
//! `resume_unbound_topup_asset_lock` does the same for one already broadcast.

use crate::backend_task::error::TaskError;
use crate::model::fee_estimation::{
    asset_lock_input_fee_duffs, asset_lock_quote_payload as credit_output_payload,
    estimate_asset_lock_core_fee_duffs,
};
use crate::model::spend_limit::{
    CoreDestinationScript, CoreSendQuoteFee, CoreSendShortfall, SpendLimitKind, SpendLimitQuote,
};
use crate::model::wallet::WalletSeedHash;
use dash_sdk::dpp::balances::credits::CREDITS_PER_DUFF;
use dash_sdk::dpp::dashcore::Txid;
use dash_sdk::dpp::dashcore::blockdata::constants::MAX_MONEY;
use dash_sdk::dpp::key_wallet::ChildIndex;
use dash_sdk::dpp::key_wallet::Utxo;
use dash_sdk::dpp::key_wallet::account::{Account, AccountType};
use dash_sdk::dpp::key_wallet::managed_account::ManagedCoreFundsAccount;
use dash_sdk::dpp::key_wallet::managed_account::managed_account_collection::ManagedAccountCollection;
use dash_sdk::dpp::key_wallet::wallet::Wallet;
use dash_sdk::dpp::key_wallet::wallet::managed_wallet_info::ManagedWalletInfo;
use dash_sdk::dpp::key_wallet::wallet::managed_wallet_info::coin_selection::{
    SelectionError, SelectionStrategy,
};
use dash_sdk::dpp::key_wallet::wallet::managed_wallet_info::fee::FeeRate;
use dash_sdk::dpp::key_wallet::wallet::managed_wallet_info::transaction_builder::{
    BuilderError, MAX_STANDARD_ASSET_LOCK_INPUTS, TransactionBuilder,
};
use dash_sdk::dpp::key_wallet::wallet::managed_wallet_info::transaction_building::AccountTypePreference;
use dash_sdk::dpp::version::PlatformVersion;
use std::collections::HashSet;
use std::sync::Arc;
use std::time::{Duration, Instant};

use super::snapshot::asset_lock_final_input_state;
use super::{
    AssetLockInputState, DEFAULT_BIP44_ACCOUNT, DetSigner, SecretPlaintext, WalletBackend,
};

/// Budget for the probe's builder work — composition observation plus quote
/// search — measured from when the blocking task starts running, so total
/// exclusive wallet access is bounded by this plus setup overhead.
const ASSET_LOCK_PROBE_LOCK_HOLD_DEADLINE: Duration = Duration::from_secs(5);
/// How long the Core-send Max search may hold the wallet-manager write lock
/// when reserved inputs make upstream's quote unbuildable.
const CORE_SEND_MAX_PROBE_LOCK_HOLD_DEADLINE: Duration = Duration::from_secs(5);
const MAX_DRAIN_SEARCH_DOUBLINGS: u32 = 40;

enum AssetLockDryRun {
    Builds(u64),
    Rejected {
        available: u64,
        required: u64,
    },
    TooManyInputs {
        count: usize,
        max: usize,
    },
    /// Final coins cannot fund the amount, but they could together with
    /// `waiting` duffs of coins that are neither confirmed nor InstantSend
    /// locked yet. Unbuildable now, and unlike a shortfall it fixes itself.
    AwaitingFinality {
        waiting: u64,
    },
}

impl AssetLockDryRun {
    fn fee_duffs(self) -> Result<u64, TaskError> {
        match self {
            Self::Builds(fee) => Ok(fee),
            Self::TooManyInputs { count, max } => {
                Err(TaskError::AssetLockTooManyInputs { count, max })
            }
            Self::Rejected {
                available,
                required,
            } => Err(TaskError::InsufficientFunds {
                available,
                required,
            }),
            Self::AwaitingFinality { waiting } => {
                Err(TaskError::AssetLockFundsAwaitingConfirmation {
                    waiting,
                    source: None,
                })
            }
        }
    }
}

enum AssetLockDrainSeed {
    Ceiling(u64),
    Unavailable,
    TooManyInputs { max: usize },
}

/// Conservative builder quote and the exact input composition it observed.
#[derive(Debug, Clone)]
pub struct AssetLockMaxAmountQuote {
    /// Largest amount proven buildable before the search deadline.
    pub amount_duffs: u64,
    /// Final, unreserved inputs visible to the builder under the wallet lock.
    pub observed_inputs: AssetLockInputState,
    /// Whether the deadline stopped the search before the exact maximum was found.
    pub is_partial: bool,
}

pub(super) struct ProbeDeadline {
    expires_at: Option<Instant>,
    timed_out: std::cell::Cell<bool>,
}

impl ProbeDeadline {
    pub(super) fn after(duration: Duration) -> Self {
        Self {
            expires_at: Instant::now().checked_add(duration),
            timed_out: std::cell::Cell::new(false),
        }
    }

    pub(super) fn unbounded() -> Self {
        Self {
            expires_at: None,
            timed_out: std::cell::Cell::new(false),
        }
    }

    pub(super) fn expired(&self) -> bool {
        let expired = self
            .expires_at
            .is_some_and(|expires_at| Instant::now() >= expires_at);
        if expired {
            self.timed_out.set(true);
        }
        expired
    }

    fn timed_out(&self) -> bool {
        self.timed_out.get()
    }
}

fn asset_lock_builder_height(info: &ManagedWalletInfo) -> u32 {
    use dash_sdk::dpp::key_wallet::wallet::managed_wallet_info::wallet_info_interface::WalletInfoInterface;

    info.last_processed_height()
}

/// The most inputs one asset lock may carry under `platform_version`.
///
/// Dash Core does not relay a larger asset lock, and Platform validates the
/// same bound. It is tighter than the builder's standard-transaction limit.
pub(super) fn asset_lock_input_cap(platform_version: &PlatformVersion) -> usize {
    usize::from(
        platform_version
            .dpp
            .state_transitions
            .identities
            .asset_locks
            .max_asset_lock_transaction_inputs,
    )
}

/// `account_types` without repeats, each kept at its first position.
fn first_occurrences(account_types: impl IntoIterator<Item = AccountType>) -> Vec<AccountType> {
    let mut seen = HashSet::new();
    account_types
        .into_iter()
        .filter(|account_type| seen.insert(*account_type))
        .collect()
}

/// The funding accounts `sources` name at `account_index`, in funding order.
/// An account present on only one side is skipped, as a pooled upstream build
/// skips it.
fn pooled_funding_account_types(
    wallet: &Wallet,
    accounts: &ManagedAccountCollection,
    sources: &[AccountTypePreference],
    account_index: ChildIndex,
) -> Vec<AccountType> {
    first_occurrences(sources.iter().flat_map(|preference| -> Vec<AccountType> {
        match preference {
            AccountTypePreference::AllDashpayReceivingFunds => accounts
                .dashpay_receival_accounts
                .keys()
                .map(|key| AccountType::DashpayReceivingFunds {
                    index: key.index,
                    user_identity_id: key.user_identity_id,
                    friend_identity_id: key.friend_identity_id,
                })
                .collect(),
            single => single.account_type(account_index).into_iter().collect(),
        }
    }))
    .into_iter()
    .filter(|account_type| {
        wallet.accounts.account_of_type(*account_type).is_some()
            && accounts.funds_account(account_type).is_some()
    })
    .collect()
}

/// [`pooled_funding_account_types`], each account cloned with its keys.
fn pooled_funding_accounts(
    wallet: &Wallet,
    accounts: &ManagedAccountCollection,
    sources: &[AccountTypePreference],
    account_index: ChildIndex,
) -> Vec<(ManagedCoreFundsAccount, Account)> {
    pooled_funding_account_refs(wallet, accounts, sources, account_index)
        .into_iter()
        .map(|(managed, account)| (managed.clone(), account.clone()))
        .collect()
}

/// [`pooled_funding_account_types`], each account borrowed with its keys.
fn pooled_funding_account_refs<'a>(
    wallet: &'a Wallet,
    accounts: &'a ManagedAccountCollection,
    sources: &[AccountTypePreference],
    account_index: ChildIndex,
) -> Vec<(&'a ManagedCoreFundsAccount, &'a Account)> {
    pooled_funding_account_types(wallet, accounts, sources, account_index)
        .into_iter()
        .filter_map(|account_type| {
            let account = wallet.accounts.account_of_type(account_type)?;
            let managed = accounts.funds_account(&account_type)?;
            Some((managed, account))
        })
        .collect()
}

/// Every coin held by the accounts a pooled Core send funds from
/// ([`platform_wallet::SEND_FUNDING_SOURCES`] at the default account), read in
/// place. Coins of other accounts, CoinJoin among them, never fund a send.
pub(super) fn pooled_send_utxos<'a>(
    wallet: &Wallet,
    info: &'a ManagedWalletInfo,
) -> impl Iterator<Item = &'a Utxo> {
    pooled_funding_account_types(
        wallet,
        &info.accounts,
        &platform_wallet::SEND_FUNDING_SOURCES,
        ChildIndex::ZERO,
    )
    .into_iter()
    .filter_map(|account_type| info.accounts.funds_account(&account_type))
    .flat_map(|managed| managed.utxos.values())
}

/// How many coins a pooled Core send of the whole balance spends, counted as
/// platform-wallet's `pooled_max_sendable` counts them: spendable at the
/// wallet's height, worth more than their own input's fee, and no more than
/// one standard transaction carries.
pub(super) fn pooled_send_input_count(wallet: &Wallet, info: &ManagedWalletInfo) -> usize {
    use crate::model::fee_estimation::{CORE_STANDARD_TX_MAX_INPUTS, core_send_input_fee_duffs};
    use dash_sdk::dpp::key_wallet::wallet::managed_wallet_info::wallet_info_interface::WalletInfoInterface;
    let height = info.last_processed_height();
    let input_fee = core_send_input_fee_duffs();
    pooled_send_utxos(wallet, info)
        .filter(|utxo| utxo.is_spendable(height) && utxo.value() > input_fee)
        .count()
        .min(CORE_STANDARD_TX_MAX_INPUTS)
}

/// What a non-broadcasting asset-lock dry run prices against: the funding
/// accounts the real build pools, the height it builds at, and the protocol's
/// asset-lock input cap.
///
/// The pool mirrors [`platform_wallet::ASSET_LOCK_FUNDING_SOURCES`] at the
/// default account index — the set every exact-amount asset lock DET builds
/// draws from. The dry run applies the asset-lock cap before prompting for
/// secrets. Upstream also checks exact amounts and drains before broadcast,
/// and refuses to resend an oversized tracked lock without a local finality proof.
pub(super) struct AssetLockFundingPool {
    accounts: Vec<(ManagedCoreFundsAccount, Account)>,
    current_height: u32,
    max_inputs: usize,
}

impl AssetLockFundingPool {
    pub(super) fn from_wallet(
        wallet: &Wallet,
        info: &ManagedWalletInfo,
        max_inputs: usize,
    ) -> Self {
        let (accounts, current_height) = Self::borrowed_from_wallet(wallet, info);
        Self {
            accounts: accounts
                .into_iter()
                .map(|(managed, account)| (managed.clone(), account.clone()))
                .collect(),
            current_height,
            max_inputs,
        }
    }

    /// The accounts [`Self::from_wallet`] pools, borrowed in place rather
    /// than cloned, and the height its builds run at.
    pub(super) fn borrowed_from_wallet<'a>(
        wallet: &'a Wallet,
        info: &'a ManagedWalletInfo,
    ) -> (Vec<(&'a ManagedCoreFundsAccount, &'a Account)>, u32) {
        (
            pooled_funding_account_refs(
                wallet,
                &info.accounts,
                &platform_wallet::ASSET_LOCK_FUNDING_SOURCES,
                ChildIndex::ZERO,
            ),
            asset_lock_builder_height(info),
        )
    }

    /// A pool of one account, for tests that fund a single account by hand.
    #[cfg(test)]
    pub(super) fn for_account(
        managed_account: &ManagedCoreFundsAccount,
        account: &Account,
        current_height: u32,
        max_inputs: usize,
    ) -> Self {
        Self {
            accounts: vec![(managed_account.clone(), account.clone())],
            current_height,
            max_inputs,
        }
    }

    pub(super) fn accounts(&self) -> &[(ManagedCoreFundsAccount, Account)] {
        &self.accounts
    }

    pub(super) fn current_height(&self) -> u32 {
        self.current_height
    }

    /// Value of every input an asset lock may spend: final and mature.
    fn final_input_values(&self) -> impl Iterator<Item = u64> + '_ {
        self.accounts
            .iter()
            .flat_map(|(managed, _)| managed.utxos.values())
            .filter(|utxo| {
                (utxo.is_confirmed || utxo.is_instantlocked)
                    && utxo.is_spendable(self.current_height)
            })
            .map(|utxo| utxo.value())
    }

    /// Build `builder` unsigned against fresh clones of the pool's accounts,
    /// then release whatever the build reserved.
    ///
    /// `ManagedCoreFundsAccount::clone` shares the live `ReservationSet`
    /// (`Arc<Mutex<_>>`; source of truth: key-wallet's
    /// `managed_account/reservation.rs` doc comment), so every successful dry
    /// run reserves real wallet outpoints in each account it drew from. The
    /// release MUST run on every success path; dropping it silently strands
    /// real UTXOs for the 24-block TTL. The owner guard frees only what this
    /// build reserved, never a concurrent build's re-reservation.
    fn dry_build(
        &self,
        builder: TransactionBuilder,
    ) -> Result<(dash_sdk::dpp::dashcore::Transaction, u64), BuilderError> {
        let mut accounts = self.accounts.clone();
        let mut builder = builder
            .set_fee_rate(platform_wallet::core_fee_rate())
            .set_current_height(self.current_height);
        for (managed, account) in accounts.iter_mut() {
            builder = builder.add_funding(managed, account);
        }
        let (transaction, fee, reservation) =
            builder.require_final_inputs().build_unsigned_reserved()?;
        if let Some(token) = reservation {
            for (managed, _) in &accounts {
                managed.release_reservation_if_owner(&transaction, token);
            }
        }
        Ok((transaction, fee))
    }

    fn quote_fee_duffs(&self, amount_duffs: u64) -> Result<u64, BuilderError> {
        self.amount_fee_with_strategy(amount_duffs, None)
    }

    fn amount_fee_with_strategy(
        &self,
        amount_duffs: u64,
        strategy: Option<SelectionStrategy>,
    ) -> Result<u64, BuilderError> {
        let mut builder =
            TransactionBuilder::new().set_special_payload(credit_output_payload(amount_duffs));
        if let Some(strategy) = strategy {
            builder = builder.set_selection_strategy(strategy);
        }
        let (transaction, fee) = self.dry_build(builder)?;
        if transaction.input.len() > self.max_inputs {
            return Err(BuilderError::TooManyInputs {
                count: transaction.input.len(),
                max: self.max_inputs,
            });
        }
        Ok(fee)
    }
}

fn dry_run_asset_lock_amount(
    pool: &AssetLockFundingPool,
    amount_duffs: u64,
) -> Result<AssetLockDryRun, BuilderError> {
    classify_asset_lock_trial(
        pool.quote_fee_duffs(amount_duffs),
        amount_duffs,
        pool.max_inputs,
    )
}

// INTENTIONAL(upstream-bnb-dos): default `BranchAndBound` is algorithmically
// bounded by rust-dashcore#919's suffix-sum feasibility prune and node budget
// (`BNB_NODE_BUDGET`), which closes rust-dashcore#918. That covers every
// default-strategy build here: the asset-lock dry runs and their Max searches
// (`dry_run_asset_lock_amount*`), and the Core payment dry run, its Max search
// and the real send (`dry_run_core_payment`, `largest_core_payment_at_most`,
// `core_payment_builder`). The aggregate quotes still have a deadline because
// they perform many individually bounded selections under a write lock.
// Confirmed present: this crate's `Cargo.toml` pins `platform` to rev
// 9b3bb433708daa33e0118be2c80ad056796b074c, whose workspace pins rust-dashcore
// (`key-wallet`) to rev 1f28b686623c72b517e6620050d06da1945f973f, and that
// rev's `key-wallet/src/wallet/managed_wallet_info/coin_selection.rs` carries
// the prune and the budget. Re-verify whenever either pin moves — the
// key-wallet reference is a rev, so it cannot drift on its own.
fn dry_run_asset_lock_amount_with_strategy(
    pool: &AssetLockFundingPool,
    amount_duffs: u64,
    selection_strategy: Option<SelectionStrategy>,
) -> Result<AssetLockDryRun, BuilderError> {
    classify_asset_lock_trial(
        pool.amount_fee_with_strategy(amount_duffs, selection_strategy),
        amount_duffs,
        pool.max_inputs,
    )
}

fn classify_asset_lock_trial(
    outcome: Result<u64, BuilderError>,
    amount_duffs: u64,
    max_inputs: usize,
) -> Result<AssetLockDryRun, BuilderError> {
    match outcome {
        Ok(fee) => Ok(AssetLockDryRun::Builds(fee)),
        Err(BuilderError::CoinSelection(SelectionError::NoUtxosAvailable)) => {
            Ok(AssetLockDryRun::Rejected {
                available: 0,
                required: amount_duffs,
            })
        }
        Err(BuilderError::CoinSelection(SelectionError::InsufficientFunds {
            available,
            required,
        }))
        | Err(BuilderError::InsufficientFunds {
            available,
            required,
        }) => Ok(AssetLockDryRun::Rejected {
            available,
            required,
        }),
        Err(BuilderError::TooManyInputs { count, max }) => Ok(AssetLockDryRun::TooManyInputs {
            count,
            max: max.min(max_inputs),
        }),
        Err(BuilderError::FundsAwaitingFinality { waiting }) => {
            Ok(AssetLockDryRun::AwaitingFinality { waiting })
        }
        Err(source) => Err(source),
    }
}

fn asset_lock_drain_ceiling(
    pool: &AssetLockFundingPool,
    deadline: &ProbeDeadline,
) -> Result<AssetLockDrainSeed, BuilderError> {
    if deadline.expired() {
        return Ok(AssetLockDrainSeed::Unavailable);
    }
    let builder = TransactionBuilder::new()
        .set_selection_strategy(SelectionStrategy::All)
        .set_special_payload(credit_output_payload(1));

    match pool.dry_build(builder) {
        Ok((transaction, _)) if transaction.input.len() > pool.max_inputs => {
            Ok(AssetLockDrainSeed::TooManyInputs {
                max: pool.max_inputs,
            })
        }
        Ok((transaction, _)) => transaction
            .output
            .first()
            .map(|output| AssetLockDrainSeed::Ceiling(output.value))
            .ok_or_else(|| {
                BuilderError::InvalidData("asset-lock drain produced no credit output".into())
            }),
        Err(BuilderError::CoinSelection(SelectionError::NoUtxosAvailable))
        | Err(BuilderError::CoinSelection(SelectionError::InsufficientFunds { .. }))
        | Err(BuilderError::InsufficientFunds { .. })
        // Only coins that are not final yet could fund a drain: the Max is
        // zero until they confirm, which is a known answer, not a failed read.
        | Err(BuilderError::FundsAwaitingFinality { .. }) => Ok(AssetLockDrainSeed::Unavailable),
        Err(BuilderError::TooManyInputs { max, .. }) => Ok(AssetLockDrainSeed::TooManyInputs {
            max: max.min(pool.max_inputs),
        }),
        Err(source) => Err(source),
    }
}

fn asset_lock_input_cap_upper_bound(pool: &AssetLockFundingPool, max_inputs: usize) -> u64 {
    // A coin worth less than its input fee lowers a drain, but the exact-amount
    // selector can leave it behind. No permitted subset beats the best net inputs.
    let input_fee = asset_lock_input_fee_duffs();
    let mut values: Vec<_> = pool
        .final_input_values()
        .filter(|value| *value > input_fee)
        .collect();
    values.sort_unstable_by(|left, right| right.cmp(left));
    values.truncate(max_inputs.min(MAX_STANDARD_ASSET_LOCK_INPUTS));
    let no_change_fee = estimate_asset_lock_core_fee_duffs(values.len());
    values
        .into_iter()
        .fold(0_u64, u64::saturating_add)
        .saturating_sub(no_change_fee)
}

fn largest_first_asset_lock_max_below(
    pool: &AssetLockFundingPool,
    upper_bound: u64,
    deadline: &ProbeDeadline,
) -> Result<u64, BuilderError> {
    let mut low = 0;
    let mut high = upper_bound;
    while low < high {
        if deadline.expired() {
            return Ok(low);
        }
        let candidate = low + (high - low).div_ceil(2);
        match dry_run_asset_lock_amount_with_strategy(
            pool,
            candidate,
            Some(SelectionStrategy::LargestFirst),
        )? {
            AssetLockDryRun::Builds(_) => low = candidate,
            AssetLockDryRun::Rejected { .. }
            | AssetLockDryRun::TooManyInputs { .. }
            | AssetLockDryRun::AwaitingFinality { .. } => high = candidate - 1,
        }
    }
    Ok(low)
}

fn default_strategy_max_from_seed(
    pool: &AssetLockFundingPool,
    seed: u64,
    upper_bound: u64,
    deadline: &ProbeDeadline,
) -> Result<u64, BuilderError> {
    if deadline.expired() {
        return Ok(0);
    }
    if !matches!(
        dry_run_asset_lock_amount(pool, seed)?,
        AssetLockDryRun::Builds(_)
    ) {
        return asset_lock_max_below_upper_bound(pool, seed, deadline);
    }

    let mut low = seed;
    let mut step = 1_u64;
    while low < upper_bound {
        if deadline.expired() {
            return Ok(low);
        }
        let candidate = seed.saturating_add(step).min(upper_bound);
        match dry_run_asset_lock_amount(pool, candidate)? {
            AssetLockDryRun::Builds(_) if candidate == upper_bound => return Ok(candidate),
            AssetLockDryRun::Builds(_) => {
                low = candidate;
                step = step.saturating_mul(2);
            }
            AssetLockDryRun::Rejected { .. }
            | AssetLockDryRun::TooManyInputs { .. }
            | AssetLockDryRun::AwaitingFinality { .. } => {
                let mut high = candidate - 1;
                while low < high {
                    if deadline.expired() {
                        return Ok(low);
                    }
                    let midpoint = low + (high - low).div_ceil(2);
                    match dry_run_asset_lock_amount(pool, midpoint)? {
                        AssetLockDryRun::Builds(_) => low = midpoint,
                        AssetLockDryRun::Rejected { .. }
                        | AssetLockDryRun::TooManyInputs { .. }
                        | AssetLockDryRun::AwaitingFinality { .. } => high = midpoint - 1,
                    }
                }
                return Ok(low);
            }
        }
    }
    Ok(low)
}

fn asset_lock_max_with_input_cap(
    pool: &AssetLockFundingPool,
    max_inputs: usize,
    deadline: &ProbeDeadline,
) -> Result<u64, BuilderError> {
    if deadline.expired() {
        return Ok(0);
    }
    let upper_bound = asset_lock_input_cap_upper_bound(pool, max_inputs);
    if deadline.expired() {
        return Ok(0);
    }
    if upper_bound == 0
        || matches!(
            dry_run_asset_lock_amount(pool, upper_bound)?,
            AssetLockDryRun::Builds(_)
        )
    {
        return Ok(upper_bound);
    }
    let largest_first_seed = largest_first_asset_lock_max_below(pool, upper_bound, deadline)?;
    // Branch-and-bound's exact-match sizing looks one P2PKH input ahead; this
    // is only a starting point, and default-strategy probes remain authoritative.
    let seed = largest_first_seed.saturating_sub(asset_lock_input_fee_duffs());
    default_strategy_max_from_seed(pool, seed, upper_bound, deadline)
}

fn asset_lock_max_below_upper_bound(
    pool: &AssetLockFundingPool,
    upper_bound: u64,
    deadline: &ProbeDeadline,
) -> Result<u64, BuilderError> {
    let mut step = 1_u64;
    let mut high = upper_bound;
    for _ in 0..MAX_DRAIN_SEARCH_DOUBLINGS {
        if deadline.expired() {
            return Ok(0);
        }
        let candidate = upper_bound.saturating_sub(step);
        match dry_run_asset_lock_amount(pool, candidate)? {
            AssetLockDryRun::Builds(_) => {
                let mut low = candidate;
                while low < high {
                    if deadline.expired() {
                        return Ok(low);
                    }
                    let midpoint = low + (high - low).div_ceil(2);
                    match dry_run_asset_lock_amount(pool, midpoint)? {
                        AssetLockDryRun::Builds(_) => low = midpoint,
                        AssetLockDryRun::Rejected { .. }
                        | AssetLockDryRun::TooManyInputs { .. }
                        | AssetLockDryRun::AwaitingFinality { .. } => high = midpoint - 1,
                    }
                }
                return Ok(low);
            }
            AssetLockDryRun::Rejected { .. }
            | AssetLockDryRun::TooManyInputs { .. }
            | AssetLockDryRun::AwaitingFinality { .. }
                if candidate == 0 =>
            {
                return Ok(0);
            }
            AssetLockDryRun::Rejected { .. }
            | AssetLockDryRun::TooManyInputs { .. }
            | AssetLockDryRun::AwaitingFinality { .. } => {
                high = candidate - 1;
                step = step.saturating_mul(2);
            }
        }
    }

    full_range_asset_lock_max_amount(pool, None, deadline)
}

fn full_range_asset_lock_max_amount(
    pool: &AssetLockFundingPool,
    input_cap: Option<usize>,
    deadline: &ProbeDeadline,
) -> Result<u64, BuilderError> {
    if let Some(max_inputs) = input_cap {
        return asset_lock_max_with_input_cap(pool, max_inputs, deadline);
    }

    if deadline.expired() {
        return Ok(0);
    }

    let mut high = match dry_run_asset_lock_amount(pool, MAX_MONEY.saturating_add(1))? {
        AssetLockDryRun::Rejected { available, .. } => available,
        // No amount above what the final coins hold can build.
        AssetLockDryRun::AwaitingFinality { .. } => {
            pool.final_input_values().fold(0_u64, u64::saturating_add)
        }
        AssetLockDryRun::Builds(_) => MAX_MONEY,
        AssetLockDryRun::TooManyInputs { max, .. } => {
            return asset_lock_max_with_input_cap(pool, max, deadline);
        }
    };
    let mut low = 0;

    while low < high {
        if deadline.expired() {
            return Ok(low);
        }
        let candidate = low + (high - low).div_ceil(2);
        match dry_run_asset_lock_amount(pool, candidate)? {
            AssetLockDryRun::Builds(_) => low = candidate,
            AssetLockDryRun::Rejected { .. }
            | AssetLockDryRun::TooManyInputs { .. }
            | AssetLockDryRun::AwaitingFinality { .. } => high = candidate - 1,
        }
    }

    Ok(low)
}

/// Return the largest credit-output amount the real asset-lock builder accepts
/// within the asset-lock input cap.
///
/// A full drain bounds wallets with economical inputs. If including every coin
/// would lose value or exceed the cap, start with the best economical inputs.
/// The exact selector verifies the resulting ceiling.
fn asset_lock_max_amount_from_pool_until(
    pool: &AssetLockFundingPool,
    deadline: &ProbeDeadline,
) -> Result<u64, BuilderError> {
    let input_fee = asset_lock_input_fee_duffs();
    if pool.final_input_values().any(|value| value <= input_fee) {
        return asset_lock_max_with_input_cap(pool, pool.max_inputs, deadline);
    }
    let drain_ceiling = match asset_lock_drain_ceiling(pool, deadline)? {
        AssetLockDrainSeed::Ceiling(ceiling) => ceiling,
        AssetLockDrainSeed::Unavailable => return Ok(0),
        AssetLockDrainSeed::TooManyInputs { max } => {
            return full_range_asset_lock_max_amount(pool, Some(max), deadline);
        }
    };
    asset_lock_max_below_upper_bound(pool, drain_ceiling, deadline)
}

#[cfg(test)]
fn asset_lock_max_amount_from_pool(pool: &AssetLockFundingPool) -> Result<u64, BuilderError> {
    asset_lock_max_amount_from_pool_until(pool, &ProbeDeadline::unbounded())
}

impl WalletBackend {
    /// The protocol's asset-lock input cap, at the SDK's platform version.
    fn asset_lock_input_cap(&self) -> usize {
        asset_lock_input_cap(self.sdk().version())
    }

    /// Query the largest asset-lock credit output accepted by the live wallet.
    ///
    /// This is the non-broadcasting counterpart of [`Self::create_asset_lock_proof`].
    /// It runs off the UI thread against the upstream wallet manager and never
    /// exposes or reconstructs UTXO selection in the UI.
    pub async fn asset_lock_max_amount(
        &self,
        seed_hash: &WalletSeedHash,
    ) -> Result<AssetLockMaxAmountQuote, TaskError> {
        self.asset_lock_max_amount_with_timeout(seed_hash, ASSET_LOCK_PROBE_LOCK_HOLD_DEADLINE)
            .await
    }

    async fn asset_lock_max_amount_with_timeout(
        &self,
        seed_hash: &WalletSeedHash,
        timeout: Duration,
    ) -> Result<AssetLockMaxAmountQuote, TaskError> {
        let spend_key = self.spend_quote_key(seed_hash)?;
        self.with_asset_lock_pool(seed_hash, None, move |pool| {
            // Started here — not on the async side — so blocking-pool queueing
            // delay is not charged against the builder-work budget.
            let deadline = ProbeDeadline::after(timeout);
            let Some(observed_inputs) = asset_lock_final_input_state(pool, &deadline)? else {
                // The budget ran out before the composition was fully
                // observed: return the provably-safe empty quote instead of
                // continuing to hold the wallet-manager lock. The default
                // (empty) key only matches a genuinely-empty composition, so
                // validation stays fail-closed.
                return Ok(AssetLockMaxAmountQuote {
                    amount_duffs: 0,
                    observed_inputs: AssetLockInputState::default(),
                    is_partial: true,
                });
            };
            let amount_duffs = asset_lock_max_amount_from_pool_until(pool, &deadline)?;
            let is_partial = deadline.timed_out();
            Ok(AssetLockMaxAmountQuote {
                amount_duffs,
                observed_inputs: observed_inputs.with_spend_key(spend_key),
                is_partial,
            })
        })
        .await?
        .map_err(|source| TaskError::AssetLockBalanceQueryFailed {
            source: Box::new(source),
        })
    }

    /// The largest amount, in credits, the upstream builder for `kind`
    /// accepts from this wallet now — the amount behind that operation's Max.
    ///
    /// Both quotes come from upstream and price the same rules the real build
    /// applies: a Core send pools the accounts `SEND_FUNDING_SOURCES` names,
    /// with no change and the input cap, narrowed to what the build accepts
    /// around inputs other builds have reserved; shielding from Platform
    /// follows the shield planner's address order, minimum input and
    /// input-count limit.
    pub async fn spend_limit_credits(
        &self,
        seed_hash: &WalletSeedHash,
        kind: SpendLimitKind,
    ) -> Result<u64, TaskError> {
        self.spend_limit(seed_hash, kind)
            .await
            .map(|quote| quote.max_credits)
    }

    /// [`Self::spend_limit_credits`], with what a Core send's Max was proven
    /// against: the fee its build charged and the coins the build could spend,
    /// which price the fee a Core send shows.
    pub async fn spend_limit(
        &self,
        seed_hash: &WalletSeedHash,
        kind: SpendLimitKind,
    ) -> Result<SpendLimitQuote, TaskError> {
        let wallet = self.resolve_wallet(seed_hash).await?;
        let quote_failed = |source: platform_wallet::error::PlatformWalletError| {
            TaskError::SpendLimitQueryFailed {
                source: Arc::new(Box::new(source).into()),
            }
        };
        match kind {
            SpendLimitKind::CoreSend { destination } => {
                // The UI keys this quote on the revision it read before
                // dispatch, so an operation opening after this check leaves
                // the result stale rather than current.
                self.spend_quote_key(seed_hash)?;
                let core = wallet.core();
                let upper_duffs = core
                    .pooled_max_sendable(
                        &platform_wallet::SEND_FUNDING_SOURCES,
                        DEFAULT_BIP44_ACCOUNT,
                        // The finalizer receives our key-wallet builder, which uses its default rate.
                        Some(FeeRate::default()),
                    )
                    .await
                    .map_err(quote_failed)?;
                if upper_duffs == 0 {
                    // No coin is worth its input: none spendable at all, or
                    // too small to pay for its own spend.
                    let spendable_duffs = core
                        .pooled_spendable_balance(
                            &platform_wallet::SEND_FUNDING_SOURCES,
                            DEFAULT_BIP44_ACCOUNT,
                        )
                        .await
                        .map_err(quote_failed)?;
                    let reason = if spendable_duffs == 0 {
                        CoreSendShortfall::NothingSpendable
                    } else {
                        CoreSendShortfall::BelowFee
                    };
                    return Err(TaskError::CoreSendMaxUnavailable { reason });
                }
                let search = self
                    .core_send_max_within_reservations(&wallet, upper_duffs, destination)
                    .await?;
                let (proven_duffs, fee_at_max_duffs) = search.proven.unwrap_or_default();
                let duffs = core_send_search_outcome(proven_duffs, search.timed_out)?;
                let max_duffs =
                    crate::model::fee_estimation::core_send_max_duffs(duffs, fee_at_max_duffs);
                // The search proves the build, not relay policy: a payment
                // below its script's dust threshold builds but is never
                // relayed. Upstream's quote already refuses a pool that nets
                // below dust, so a Max narrowed below it is held back by
                // another build's reservation.
                let dust_duffs = destination.dust_threshold_duffs();
                match max_duffs {
                    max_duffs if max_duffs < dust_duffs => Err(TaskError::CoreSendMaxUnavailable {
                        reason: if duffs < upper_duffs {
                            CoreSendShortfall::HeldByPendingTransaction
                        } else {
                            CoreSendShortfall::BelowFee
                        },
                    }),
                    max_duffs => Ok(SpendLimitQuote {
                        max_credits: max_duffs.saturating_mul(CREDITS_PER_DUFF),
                        core_fee: Some(CoreSendQuoteFee {
                            fee_at_max_duffs,
                            spendable_input_count: search.spendable_input_count,
                            spendable_total_duffs: search.spendable_total_duffs,
                        }),
                    }),
                }
            }
            SpendLimitKind::ShieldFromPlatform => {
                // As for a Core send: the UI keys this quote on the revision
                // it read before dispatch, so a shield opening after this
                // check leaves the result stale rather than current.
                self.platform_shield_quote_key(seed_hash)?;
                wallet
                    // The payment account `ShieldFromBalance` shields from.
                    .shielded_shield_preflight(super::SHIELD_FROM_BALANCE_PAYMENT_ACCOUNT)
                    .await
                    .map(|preflight| SpendLimitQuote {
                        max_credits: if preflight.can_shield {
                            crate::model::fee_estimation::shield_from_balance_max_credits(
                                preflight.max_shieldable_credits,
                                self.sdk().version(),
                            )
                        } else {
                            0
                        },
                        core_fee: None,
                    })
                    .map_err(quote_failed)
            }
        }
    }

    /// Narrow upstream's Core-send quote to what the pooled build accepts now
    /// for a payment to a `destination` script.
    ///
    /// `pooled_max_sendable` prices a P2PKH output, while the build prices
    /// the real one: a smaller script raises the ceiling by the fee its saved
    /// bytes cost. It also counts inputs another in-flight build has
    /// reserved, which can only make the real ceiling lower. The quote is
    /// confirmed with the same reservation-aware dry run a send runs; when a
    /// reservation bites, the largest amount that builds is searched for
    /// below it, under the wallet-manager write lock and a deadline that
    /// settles on the largest amount already proven. Under the same lock it
    /// also counts the coins the pooled build can spend, through an all-coins
    /// drain, so the fee shown is priced from the same selection as the Max.
    // TODO(upstream): make `CoreWallet::pooled_max_sendable` leave out
    // reserved inputs so this search can go (no dashpay/platform issue yet).
    async fn core_send_max_within_reservations(
        &self,
        wallet: &platform_wallet::PlatformWallet,
        upper_duffs: u64,
        destination: CoreDestinationScript,
    ) -> Result<CoreSendMaxSearch, TaskError> {
        if upper_duffs == 0 {
            return Ok(CoreSendMaxSearch {
                proven: None,
                timed_out: false,
                spendable_input_count: 0,
                spendable_total_duffs: Some(0),
            });
        }
        let wallet_id = wallet.wallet_id();
        let network = self.inner.network;
        let recipient = core_quote_recipient(network, destination);
        let upper_duffs = upper_duffs.saturating_add(fee_saved_against_p2pkh(network, &recipient));
        let wallet_manager = Arc::clone(wallet.wallet_manager()).write_owned().await;
        tokio::task::spawn_blocking(move || {
            let deadline = ProbeDeadline::after(CORE_SEND_MAX_PROBE_LOCK_HOLD_DEADLINE);
            let (key_wallet, info) = wallet_manager
                .get_wallet_and_info(&wallet_id)
                .ok_or(TaskError::WalletStateInconsistent)?;
            let largest = largest_core_payment_at_most(
                key_wallet,
                &info.core_wallet,
                &recipient,
                upper_duffs,
                &deadline,
            )
            .map_err(core_send_search_failed)?;
            // More coins than one transaction spends: upstream refuses the
            // drain, and no build can select more than the input cap.
            let (spendable_input_count, spendable_total_duffs) =
                match pooled_spendable_coins(key_wallet, &info.core_wallet, &recipient) {
                    Ok((count, total)) => (count, Some(total)),
                    Err(_) => (
                        crate::model::fee_estimation::CORE_STANDARD_TX_MAX_INPUTS,
                        None,
                    ),
                };
            Ok(CoreSendMaxSearch {
                proven: largest,
                timed_out: deadline.timed_out(),
                spendable_input_count,
                spendable_total_duffs,
            })
        })
        .await?
    }

    /// Refuse an exact-amount asset lock that would need more inputs than the
    /// protocol accepts, that the wallet cannot fund, or that only coins still
    /// awaiting confirmation could fund.
    ///
    /// The same dry run the Max probe uses avoids asking for secrets when
    /// the amount cannot fit. Other funding kinds are checked upstream.
    ///
    /// Every asset-lock path runs it twice: before the secret session, so a
    /// doomed lock never prompts, and again inside the session immediately
    /// before the upstream build, because the wallet can change while the user
    /// types a password. Upstream checks the cap atomically with the actual
    /// build before broadcast, covering selection changes between this dry
    /// run and the build.
    pub(super) async fn ensure_asset_lock_within_input_cap(
        &self,
        seed_hash: &WalletSeedHash,
        funding: &platform_wallet::wallet::asset_lock::AssetLockFunding,
    ) -> Result<(), TaskError> {
        let platform_wallet::wallet::asset_lock::AssetLockFunding::FromWalletBalance {
            amount_duffs,
            ..
        } = funding
        else {
            return Ok(());
        };
        self.ensure_asset_lock_amount_within_input_cap(seed_hash, *amount_duffs)
            .await
    }

    async fn ensure_asset_lock_amount_within_input_cap(
        &self,
        seed_hash: &WalletSeedHash,
        amount_duffs: u64,
    ) -> Result<(), TaskError> {
        match self
            .with_asset_lock_pool(seed_hash, None, move |pool| {
                dry_run_asset_lock_amount(pool, amount_duffs)
            })
            .await?
        {
            Ok(outcome) => outcome.fee_duffs().map(drop),
            // Preserve the real builder's error for unexpected build failures.
            Err(_) => Ok(()),
        }
    }

    /// The miner fee charged by the real input selection for an exact credit output.
    pub async fn asset_lock_fee_duffs(
        &self,
        seed_hash: &WalletSeedHash,
        lock_amount_duffs: u64,
    ) -> Result<(u64, AssetLockInputState), TaskError> {
        let spend_key = self.spend_quote_key(seed_hash)?;
        let budget = ASSET_LOCK_PROBE_LOCK_HOLD_DEADLINE;
        let deadline = ProbeDeadline::after(budget);
        self.with_asset_lock_pool(seed_hash, Some(budget), move |pool| {
            let map_failure = |source| TaskError::AssetLockBalanceQueryFailed {
                source: Box::new(source),
            };
            if deadline.expired() {
                return Err(TaskError::AssetLockFeeQuoteTimedOut);
            }
            let observed = asset_lock_final_input_state(pool, &deadline)
                .map_err(map_failure)?
                .ok_or(TaskError::AssetLockFeeQuoteTimedOut)?;
            let fee = dry_run_asset_lock_amount(pool, lock_amount_duffs)
                .map_err(map_failure)?
                .fee_duffs()?;
            Ok((fee, observed.with_spend_key(spend_key)))
        })
        .await?
    }

    /// Keep all dry-run reservations under the same exclusive boundary as real builds.
    async fn with_asset_lock_pool<T: Send + 'static>(
        &self,
        seed_hash: &WalletSeedHash,
        lock_timeout: Option<Duration>,
        probe: impl FnOnce(&AssetLockFundingPool) -> T + Send + 'static,
    ) -> Result<T, TaskError> {
        let wallet = self.resolve_wallet(seed_hash).await?;
        let wallet_id = wallet.wallet_id();
        let max_inputs = self.asset_lock_input_cap();
        let acquire = Arc::clone(wallet.wallet_manager()).write_owned();
        let wallet_manager = match lock_timeout {
            Some(wait) => tokio::time::timeout(wait, acquire)
                .await
                .map_err(|_| TaskError::AssetLockFeeQuoteTimedOut)?,
            None => acquire.await,
        };
        let pool = {
            let (key_wallet, info) = wallet_manager
                .get_wallet_and_info(&wallet_id)
                .ok_or(TaskError::WalletStateInconsistent)?;
            AssetLockFundingPool::from_wallet(key_wallet, &info.core_wallet, max_inputs)
        };
        tokio::task::spawn_blocking(move || {
            let outcome = probe(&pool);
            drop(wallet_manager);
            outcome
        })
        .await
        .map_err(TaskError::from)
    }

    /// Derive the secp256k1 [`PrivateKey`](dash_sdk::dpp::dashcore::PrivateKey) at `path` from a held HD seed.
    /// Used after `create_asset_lock_proof` to obtain the one-time
    /// credit-output key needed to sign DET-retained non-identity state
    /// transitions (Platform-address top-up, shielded deposit). The seed is
    /// the one already held open by the surrounding `with_secret_session`
    /// scope, so this never re-prompts.
    fn derive_private_key_from_held(
        &self,
        plaintext: SecretPlaintext<'_>,
        path: &dash_sdk::dpp::key_wallet::bip32::DerivationPath,
    ) -> Result<dash_sdk::dpp::dashcore::PrivateKey, TaskError> {
        let seed = plaintext.expose_hd_seed().ok_or(TaskError::WalletLocked)?;
        let xprv = path
            .derive_priv_ecdsa_for_master_seed(seed, self.inner.network)
            .map_err(|source| TaskError::WalletBackend {
                source: Arc::new(platform_wallet::error::PlatformWalletError::KeyDerivation(
                    source.to_string(),
                )),
            })?;
        Ok(xprv.to_priv())
    }

    /// Test-only probe that the chokepoint can decrypt the seed for
    /// `seed_hash` without a prompt (the no-password / unprotected fast-path)
    /// AND that the resulting [`DetSigner`] actually produces a signature.
    /// Mirrors the production signing precondition so a regression on the
    /// no-password cold-boot path — decrypt or sign — is caught. The
    /// unprotected seed resolves with no interaction.
    #[cfg(test)]
    pub(crate) async fn assert_can_sign(
        &self,
        seed_hash: &WalletSeedHash,
    ) -> Result<(), TaskError> {
        use dash_sdk::dpp::key_wallet::bip32::DerivationPath;
        use dash_sdk::dpp::key_wallet::signer::Signer;

        let scope = Self::hd_scope(seed_hash);
        let path: DerivationPath = "m/44'/1'/0'/0/0"
            .parse()
            .expect("static derivation path parses");
        self.inner
            .secret_access
            .with_secret_session(&scope, async |session| {
                let signer = DetSigner::from_held(session.plaintext(), self.inner.network);
                // Drive a real sign, not just signer construction: a derive or
                // sign regression must fail here.
                signer
                    .sign_ecdsa(&path, [0x11u8; 32])
                    .await
                    .map_err(|_| TaskError::SingleKeyCryptoFailure)?;
                Ok(())
            })
            .await
    }

    /// Build, sign, and broadcast a payment to `recipients` (`(address,
    /// duffs)`), funded from the wallet's pooled accounts. Returns the txid.
    ///
    /// The build goes through upstream's atomic finalizer with
    /// [`platform_wallet::SEND_FUNDING_SOURCES`] — BIP-44, BIP-32 and every
    /// DashPay receiving account, CoinJoin excluded, change back to BIP-44 —
    /// the same set [`Self::spend_limit_credits`] quotes Max against. A dry
    /// run of the same build runs first, before any secret is opened, so a
    /// payment no build can fund is refused with a typed error and no prompt.
    ///
    /// One [`SecretAccess::with_secret_session`](super::SecretAccess::with_secret_session) scope wraps the signing:
    /// the seed is decrypted just-in-time (one prompt for a passphrase-
    /// protected wallet, none for a no-password wallet), borrowed by the
    /// [`DetSigner`] for every input sign, and zeroized when the scope ends.
    pub async fn send_payment(
        &self,
        seed_hash: &WalletSeedHash,
        recipients: Vec<(dash_sdk::dpp::dashcore::Address, u64)>,
    ) -> Result<dash_sdk::dpp::dashcore::Txid, TaskError> {
        let _spend = self.begin_core_spend(seed_hash);
        self.ensure_core_payment_builds(seed_hash, &recipients)
            .await?;
        let requested = requested_duffs(&recipients);
        let scope = Self::hd_scope(seed_hash);
        self.inner
            .secret_access
            .with_secret_session(&scope, async |session| {
                let signer = DetSigner::from_held(session.plaintext(), self.inner.network);
                let wallet = self.resolve_wallet(seed_hash).await?;
                // Funding and reservation happen in one critical section
                // under the wallet-manager write lock inside upstream; the
                // signer runs after it drops.
                let transaction = wallet
                    .core()
                    .finalize_transaction(
                        core_payment_builder(&recipients),
                        &platform_wallet::SEND_FUNDING_SOURCES,
                        DEFAULT_BIP44_ACCOUNT,
                        &signer,
                    )
                    .await
                    .map_err(|source| map_core_finalize_error(source, requested))?;
                let txid = transaction.transaction().txid();
                // A definitive rejection releases the reservation on every
                // funding account; an ambiguous outcome keeps it.
                wallet
                    .core()
                    .broadcast_finalized_transaction(&transaction)
                    .await
                    .map_err(|e| map_core_broadcast_error(Some(txid), e))?;
                Ok(txid)
            })
            .await
    }

    /// Refuse a payment no build can fund, with the builder's own typed
    /// reason, by running the same pooled build unsigned and releasing it.
    ///
    /// Upstream's finalizer reports a too-many-inputs refusal only as text, so
    /// this dry run is what keeps that case typed. A shortfall, or an input
    /// count above the standard-transaction limit, gives balance or
    /// consolidation advice; anything else falls back to the generic
    /// payment-build error.
    // TODO(upstream): type `BuilderError::TooManyInputs` in
    // `CoreWallet::finalize_transaction`'s error so this dry run can go.
    async fn ensure_core_payment_builds(
        &self,
        seed_hash: &WalletSeedHash,
        recipients: &[(dash_sdk::dpp::dashcore::Address, u64)],
    ) -> Result<(), TaskError> {
        let wallet = self.resolve_wallet(seed_hash).await?;
        let wallet_id = wallet.wallet_id();
        let wallet_manager = wallet.wallet_manager().write().await;
        let (key_wallet, info) = wallet_manager
            .get_wallet_and_info(&wallet_id)
            .ok_or(TaskError::WalletStateInconsistent)?;
        let requested = requested_duffs(recipients);
        dry_run_core_payment(key_wallet, &info.core_wallet, recipients)
            .map(|_| ())
            .map_err(|source| match source {
                BuilderError::InsufficientFunds {
                    available,
                    required,
                }
                | BuilderError::CoinSelection(SelectionError::InsufficientFunds {
                    available,
                    required,
                }) => TaskError::InsufficientFunds {
                    available,
                    required,
                },
                BuilderError::CoinSelection(SelectionError::NoUtxosAvailable) => {
                    TaskError::InsufficientFunds {
                        available: 0,
                        required: requested,
                    }
                }
                BuilderError::TooManyInputs { count, max } => {
                    TaskError::WalletPaymentTooManyInputs { count, max }
                }
                other => TaskError::WalletPaymentBuildFailed {
                    source: Box::new(other),
                },
            })
    }

    /// Build, track, and broadcast an asset lock whose credit output DET itself
    /// spends, via the upstream `AssetLockManager`. `funding_type` selects the
    /// funding derivation; `identity_index` is the funding-account derivation
    /// index (ignored by funding types that have no per-identity account).
    /// Returns the finalized asset-lock proof, its one-time credit-output
    /// private key (derived locally from the wallet seed at the path upstream
    /// selected), and the txid.
    ///
    /// For the two index-bound identity funding types
    /// (`AssetLockFundingType::IdentityRegistration` /
    /// `AssetLockFundingType::IdentityTopUp`) the upstream
    /// `IdentityWallet::*_with_funding` orchestrators submit the
    /// Platform-side state transition themselves and never expose a
    /// credit-output `PrivateKey` — use [`Self::register_identity`] /
    /// [`Self::top_up_identity`] instead. `IdentityTopUpNotBound` has no such
    /// orchestrator: it funds a top-up of an identity outside this wallet,
    /// which the caller submits through the SDK itself.
    pub(crate) async fn create_asset_lock_proof(
        &self,
        seed_hash: &WalletSeedHash,
        amount_duffs: u64,
        funding_type: platform_wallet::AssetLockFundingType,
        identity_index: u32,
    ) -> Result<
        (
            dash_sdk::dpp::prelude::AssetLockProof,
            dash_sdk::dpp::dashcore::PrivateKey,
            dash_sdk::dpp::dashcore::Txid,
        ),
        TaskError,
    > {
        use platform_wallet::AssetLockFundingType;

        let _spend = self.begin_core_spend(seed_hash);
        self.ensure_asset_lock_amount_within_input_cap(seed_hash, amount_duffs)
            .await?;
        // One held-seed scope covers account provisioning, the funding-input
        // signer, and the credit-output key derivation, so the whole operation
        // prompts at most once and the seed zeroizes when the scope ends.
        let scope = Self::hd_scope(seed_hash);
        self.inner
            .secret_access
            .with_secret_session(&scope, async |session| {
                // Identity asset locks fund from the IdentityRegistration /
                // IdentityTopUp HD accounts, which the upstream persister never
                // reconstructs (a5538dc8). Provision them here — the single
                // chokepoint every asset-lock caller funnels through — so no
                // call site can bypass it. Idempotent. Non-identity funding
                // types are no-ops. Exhaustive — a new upstream variant must
                // force a review here instead of silently falling through.
                // Must run inside the session so the seed is available for
                // hardened xpub derivation (the live wallet is watch-only).
                match funding_type {
                    AssetLockFundingType::IdentityRegistration
                    | AssetLockFundingType::IdentityTopUp => {
                        let plaintext = session.plaintext();
                        let seed = plaintext
                            .expose_hd_seed()
                            .ok_or(TaskError::WalletStateInconsistent)?;
                        self.ensure_identity_funding_accounts(seed_hash, seed, identity_index)
                            .await?;
                    }
                    AssetLockFundingType::IdentityTopUpNotBound => {
                        let plaintext = session.plaintext();
                        let seed = plaintext
                            .expose_hd_seed()
                            .ok_or(TaskError::WalletStateInconsistent)?;
                        self.ensure_unbound_topup_funding_account(seed_hash, seed)
                            .await?;
                    }
                    AssetLockFundingType::IdentityInvitation
                    | AssetLockFundingType::AssetLockAddressTopUp
                    | AssetLockFundingType::AssetLockShieldedAddressTopUp => {}
                }
                // The wallet may have changed during the prompt.
                self.ensure_asset_lock_amount_within_input_cap(seed_hash, amount_duffs)
                    .await?;
                let signer = DetSigner::from_held(session.plaintext(), self.inner.network);
                let wallet = self.resolve_wallet(seed_hash).await?;
                let (proof, credit_output_path, out_point) = wallet
                    .asset_locks()
                    .create_funded_asset_lock_proof(
                        amount_duffs,
                        DEFAULT_BIP44_ACCOUNT,
                        funding_type,
                        identity_index,
                        &signer,
                    )
                    .await
                    // Upstream keeps both the UTXO reservation and the
                    // resumable Built row when this broadcast is ambiguous, so
                    // the generic envelope's "please retry" would advise a
                    // resend that cannot go through. It builds and broadcasts
                    // internally, so no id reaches us to watch.
                    .map_err(|e| map_core_broadcast_error(None, e))?;
                let private_key =
                    self.derive_private_key_from_held(session.plaintext(), &credit_output_path)?;
                Ok((proof, private_key, out_point.txid))
            })
            .await
    }

    /// Resume a tracked **index-less** top-up asset lock: its finalized proof
    /// plus the one-time credit-output key that signs the transition consuming
    /// it. The counterpart of [`Self::create_asset_lock_proof`] for a lock this
    /// wallet already broadcast.
    ///
    /// Only an index-less lock is eligible — see
    /// [`unbound_topup_lock_eligible`] for why the other kinds are refused.
    ///
    /// # Errors
    /// [`TaskError::AssetLockAlreadyUsed`] when the lock was already spent,
    /// [`TaskError::AssetLockNotEligibleForTopUp`] when it belongs to another
    /// role or this wallet does not track it,
    /// [`TaskError::AssetLockTransferTooManyInputs`] when the input cap blocks
    /// resending it, and [`TaskError::WalletBackend`] for other resume failures.
    pub(crate) async fn resume_unbound_topup_asset_lock(
        &self,
        seed_hash: &WalletSeedHash,
        out_point: dash_sdk::dpp::dashcore::OutPoint,
    ) -> Result<
        (
            dash_sdk::dpp::prelude::AssetLockProof,
            dash_sdk::dpp::dashcore::PrivateKey,
        ),
        TaskError,
    > {
        let tracked = self
            .list_tracked_asset_locks(seed_hash)
            .await?
            .into_iter()
            .find(|lock| lock.out_point == out_point);
        unbound_topup_lock_eligible(
            tracked
                .as_ref()
                .map(|lock| (lock.funding_type, &lock.status)),
        )?;

        let scope = Self::hd_scope(seed_hash);
        self.inner
            .secret_access
            .with_secret_session(&scope, async |session| {
                self.resume_tracked_lock_credit_key(seed_hash, out_point, session.plaintext())
                    .await
            })
            .await
    }

    /// Fund Platform addresses outside this wallet's upstream pool from a
    /// tracked lock. The one-time credit key comes from the lock's funding
    /// account in the wallet, not from DET's address cache. A lock that is
    /// untracked, already used, or reserved for another purpose is refused
    /// before the seed is opened; one held seed then covers the resume, the
    /// key derivation and the signing.
    ///
    /// # Errors
    /// See [`address_funding_lock_eligible`] for the refusals; resume
    /// failures map through [`map_asset_lock_error`], and a failed submission
    /// is returned as is, so success is never reported falsely.
    pub(crate) async fn fund_platform_addresses_from_tracked_lock(
        &self,
        seed_hash: &WalletSeedHash,
        out_point: dash_sdk::dpp::dashcore::OutPoint,
        outputs: std::collections::BTreeMap<
            dash_sdk::dpp::address_funds::PlatformAddress,
            Option<dash_sdk::dpp::balances::credits::Credits>,
        >,
        path_index: &super::PlatformPathIndex,
    ) -> Result<(), TaskError> {
        use dash_sdk::dpp::address_funds::AddressFundsFeeStrategyStep;
        use dash_sdk::platform::transition::top_up_address::TopUpAddress;

        let tracked = self
            .list_tracked_asset_locks(seed_hash)
            .await?
            .into_iter()
            .find(|lock| lock.out_point == out_point);
        address_funding_lock_eligible(
            tracked
                .as_ref()
                .map(|lock| (lock.funding_type, &lock.status)),
        )?;

        let scope = Self::hd_scope(seed_hash);
        self.inner
            .secret_access
            .with_secret_session(&scope, async |session| {
                let (proof, private_key) = self
                    .resume_tracked_lock_credit_key(seed_hash, out_point, session.plaintext())
                    .await?;
                let plaintext = session.plaintext();
                let seed = plaintext.expose_hd_seed().ok_or(TaskError::WalletLocked)?;
                let signer =
                    super::DetPlatformSigner::from_held(seed, self.inner.network, path_index);
                outputs
                    .top_up(
                        self.sdk(),
                        proof,
                        private_key,
                        vec![AddressFundsFeeStrategyStep::ReduceOutput(0)],
                        &signer,
                        None,
                    )
                    .await
                    .map(|_| ())
                    .map_err(TaskError::from)
            })
            .await
    }

    /// Resume a tracked lock and derive its one-time credit-output key from
    /// the held seed. Never retried here: a resume may rebroadcast the lock.
    async fn resume_tracked_lock_credit_key(
        &self,
        seed_hash: &WalletSeedHash,
        out_point: dash_sdk::dpp::dashcore::OutPoint,
        plaintext: SecretPlaintext<'_>,
    ) -> Result<
        (
            dash_sdk::dpp::prelude::AssetLockProof,
            dash_sdk::dpp::dashcore::PrivateKey,
        ),
        TaskError,
    > {
        let wallet = self.resolve_wallet(seed_hash).await?;
        let (proof, credit_output_path) = wallet
            .asset_locks()
            .resume_asset_lock(&out_point, None)
            .await
            .map_err(map_asset_lock_error)?;
        let private_key = self.derive_private_key_from_held(plaintext, &credit_output_path)?;
        Ok((proof, private_key))
    }
}

/// Whether a tracked lock may fund a top-up of an identity this wallet does not
/// own, given its `(funding_type, status)` — or `None` when this wallet tracks
/// no such lock.
///
/// Only the index-less kind qualifies. A lock built for a registration index is
/// reserved for this wallet's own identity at that index, and an invitation
/// voucher's credit key was handed to the invitee, so spending either here
/// would take funds earmarked elsewhere. Mirrors the role check the upstream
/// orchestrator applies to its own resume path. Pure — no I/O — so it is
/// unit-testable.
fn unbound_topup_lock_eligible(
    lock: Option<(
        platform_wallet::AssetLockFundingType,
        &platform_wallet::wallet::asset_lock::tracked::AssetLockStatus,
    )>,
) -> Result<(), TaskError> {
    use platform_wallet::AssetLockFundingType;
    use platform_wallet::wallet::asset_lock::tracked::AssetLockStatus;

    match lock {
        Some((_, AssetLockStatus::Consumed)) => Err(TaskError::AssetLockAlreadyUsed),
        Some((AssetLockFundingType::IdentityTopUpNotBound, _)) => Ok(()),
        Some(_) | None => Err(TaskError::AssetLockNotEligibleForTopUp),
    }
}

/// Whether a tracked lock may fund Platform addresses outside this wallet's
/// pool, given its `(funding_type, status)`, or `None` when this wallet tracks
/// no such lock. Only an address-funding lock qualifies, as on the pool path;
/// both matches are exhaustive so a new upstream type or status needs a
/// decision here. Pure, so it is unit-testable.
fn address_funding_lock_eligible(
    lock: Option<(
        platform_wallet::AssetLockFundingType,
        &platform_wallet::wallet::asset_lock::tracked::AssetLockStatus,
    )>,
) -> Result<(), TaskError> {
    use platform_wallet::AssetLockFundingType as F;
    use platform_wallet::wallet::asset_lock::tracked::AssetLockStatus as S;

    let Some((funding_type, status)) = lock else {
        return Err(TaskError::AssetLockAddressNotFound);
    };
    match status {
        S::Consumed | S::DrainCompleted => {
            return Err(TaskError::AssetLockAlreadyConsumed { source: None });
        }
        S::Built | S::Broadcast | S::InstantSendLocked | S::ChainLocked | S::RecoveredFromChain => {
        }
    }
    match funding_type {
        F::AssetLockAddressTopUp => Ok(()),
        F::IdentityRegistration
        | F::IdentityTopUp
        | F::IdentityTopUpNotBound
        | F::IdentityInvitation
        | F::AssetLockShieldedAddressTopUp => {
            Err(TaskError::AssetLockNotEligibleForAddressFunding { source: None })
        }
    }
}

/// The unfunded builder a Core payment to `recipients` starts from, shared by
/// the dry run and the real build so the two cannot disagree.
fn core_payment_builder(
    recipients: &[(dash_sdk::dpp::dashcore::Address, u64)],
) -> TransactionBuilder {
    recipients
        .iter()
        .fold(TransactionBuilder::new(), |builder, (address, amount)| {
            builder.add_output(address, *amount)
        })
}

/// Build the payment to `recipients` unsigned from the pooled send accounts,
/// the way upstream's finalizer funds it, then release what it reserved.
///
/// The accounts are clones sharing the live `ReservationSet`, so the release
/// MUST run on success; the owner guard frees only this build's reservation.
fn dry_run_core_payment(
    wallet: &Wallet,
    info: &ManagedWalletInfo,
    recipients: &[(dash_sdk::dpp::dashcore::Address, u64)],
) -> Result<u64, BuilderError> {
    dry_build_pooled(wallet, info, core_payment_builder(recipients)).map(|(_, fee)| fee)
}

/// The coins the pooled send build can spend now, spendable and not reserved
/// by another build, as upstream's all-coins drain to `recipient` selects
/// them: how many, and what they hold in duffs. A drain needing more inputs
/// than one transaction takes is refused like any build.
fn pooled_spendable_coins(
    wallet: &Wallet,
    info: &ManagedWalletInfo,
    recipient: &dash_sdk::dpp::dashcore::Address,
) -> Result<(usize, u64), BuilderError> {
    let builder = core_payment_builder(&[(recipient.clone(), 1)])
        .set_selection_strategy(SelectionStrategy::All);
    let (transaction, fee) = dry_build_pooled(wallet, info, builder)?;
    let sent: u64 = transaction.output.iter().map(|output| output.value).sum();
    Ok((transaction.input.len(), sent.saturating_add(fee)))
}

/// Build `builder` unsigned, funded from the pooled send accounts the way
/// upstream's finalizer funds a payment, then release what it reserved, and
/// return the transaction and the fee it charges.
fn dry_build_pooled(
    wallet: &Wallet,
    info: &ManagedWalletInfo,
    builder: TransactionBuilder,
) -> Result<(dash_sdk::dpp::dashcore::Transaction, u64), BuilderError> {
    PooledScratch::new(wallet, info).dry_build(builder)
}

/// The pooled send accounts, cloned once so a search can run many dry builds
/// without copying the wallet's funding state for each.
///
/// The clones share the live `ReservationSet`, so every successful build's
/// reservation MUST be released; the owner guard frees only that build's.
/// The change address is derived once, as a build on fresh clones derives it,
/// and set on every build, so `add_funding` never asks the scratch change pool
/// again: each build is the one a fresh pooled build would make.
struct PooledScratch {
    accounts: Vec<(ManagedCoreFundsAccount, Account)>,
    change_address: Option<dash_sdk::dpp::dashcore::Address>,
    current_height: u32,
}

impl PooledScratch {
    fn new(wallet: &Wallet, info: &ManagedWalletInfo) -> Self {
        let mut accounts = pooled_funding_accounts(
            wallet,
            &info.accounts,
            &platform_wallet::SEND_FUNDING_SOURCES,
            ChildIndex::ZERO,
        );
        // As `TransactionBuilder::add_funding` asks: each account in turn,
        // until one has a change address.
        let change_address = accounts.iter_mut().find_map(|(managed, account)| {
            managed
                .next_change_address(Some(&account.account_xpub))
                .ok()
        });
        Self {
            accounts,
            change_address,
            current_height: asset_lock_builder_height(info),
        }
    }

    fn dry_build(
        &mut self,
        builder: TransactionBuilder,
    ) -> Result<(dash_sdk::dpp::dashcore::Transaction, u64), BuilderError> {
        let mut builder = builder.set_current_height(self.current_height);
        if let Some(change_address) = &self.change_address {
            builder = builder.set_change_address(change_address.clone());
        }
        for (managed, account) in self.accounts.iter_mut() {
            builder = builder.add_funding(managed, account);
        }
        let (transaction, fee, reservation) = builder.build_unsigned_reserved()?;
        if let Some(token) = reservation {
            for (managed, _) in &self.accounts {
                managed.release_reservation_if_owner(&transaction, token);
            }
        }
        Ok((transaction, fee))
    }
}

/// The largest single payment of at most `upper_duffs` the pooled send
/// build accepts now, reservations included, with the fee that build charges.
/// `None` when no amount was proven; any builder error other than a refusal
/// to fund the amount ends the search.
fn largest_core_payment_at_most(
    wallet: &Wallet,
    info: &ManagedWalletInfo,
    recipient: &dash_sdk::dpp::dashcore::Address,
    upper_duffs: u64,
    deadline: &ProbeDeadline,
) -> Result<Option<(u64, u64)>, BuilderError> {
    // One scratch set for every probe: each probe would otherwise clone the
    // pooled accounts again under the wallet-manager write lock.
    let mut scratch = PooledScratch::new(wallet, info);
    largest_payment_at_most(upper_duffs, deadline, |amount| {
        core_payment_trial(
            scratch
                .dry_build(core_payment_builder(&[(recipient.clone(), amount)]))
                .map(|(_, fee)| fee),
        )
    })
}

/// A trial build's fee, or `None` when the build refused to fund the amount:
/// the funds fall short or need more inputs than one transaction takes.
fn core_payment_trial(build: Result<u64, BuilderError>) -> Result<Option<u64>, BuilderError> {
    match build {
        Ok(fee) => Ok(Some(fee)),
        Err(
            BuilderError::InsufficientFunds { .. }
            | BuilderError::CoinSelection(
                SelectionError::InsufficientFunds { .. } | SelectionError::NoUtxosAvailable,
            )
            | BuilderError::TooManyInputs { .. },
        ) => Ok(None),
        Err(source) => Err(source),
    }
}

/// The largest amount of at most `upper_duffs` that `trial` funds, with the
/// fee it charges. Buildability falls with the amount, so a binary search
/// finds it; when `deadline` expires first, the largest amount already proven
/// to build is returned, never a guess. A `trial` error ends the search.
fn largest_payment_at_most(
    upper_duffs: u64,
    deadline: &ProbeDeadline,
    mut trial: impl FnMut(u64) -> Result<Option<u64>, BuilderError>,
) -> Result<Option<(u64, u64)>, BuilderError> {
    if let Some(fee) = trial(upper_duffs)? {
        return Ok(Some((upper_duffs, fee)));
    }
    let mut proven = None;
    let (mut low, mut high) = (0, upper_duffs.saturating_sub(1));
    while low < high {
        if deadline.expired() {
            break;
        }
        let candidate = low + (high - low).div_ceil(2);
        match trial(candidate)? {
            Some(fee) => {
                low = candidate;
                proven = Some((candidate, fee));
            }
            None => high = candidate - 1,
        }
    }
    Ok(proven)
}

/// A Core send Max search a builder error ended, as a retryable quote failure
/// that keeps the error.
fn core_send_search_failed(source: BuilderError) -> TaskError {
    TaskError::SpendLimitQueryFailed {
        source: Arc::new(source.into()),
    }
}

/// What the reservation-aware Core send Max search found, and the coins the
/// pooled build could spend while it held the lock.
struct CoreSendMaxSearch {
    /// The largest proven payment and the fee its build charged.
    proven: Option<(u64, u64)>,
    timed_out: bool,
    spendable_input_count: usize,
    spendable_total_duffs: Option<u64>,
}

/// The Core send Max a reservation-aware search settled on. Zero is never
/// offered as Max: with time to spare it means every spendable coin is held
/// by another build; out of time, it means nothing was proven yet.
fn core_send_search_outcome(proven_duffs: u64, timed_out: bool) -> Result<u64, TaskError> {
    match proven_duffs {
        0 if timed_out => Err(TaskError::SpendLimitTimedOut),
        0 => Err(TaskError::CoreSendMaxUnavailable {
            reason: CoreSendShortfall::HeldByPendingTransaction,
        }),
        proven => Ok(proven),
    }
}

/// A stand-in payee paid through a `destination` script: the output's size,
/// not its payee, sets the fee.
fn core_quote_recipient(
    network: dash_sdk::dpp::dashcore::Network,
    destination: CoreDestinationScript,
) -> dash_sdk::dpp::dashcore::Address {
    use dash_sdk::dpp::dashcore::address::Payload;
    let payload = match destination {
        CoreDestinationScript::PubkeyHash => {
            Payload::PubkeyHash(dash_sdk::dpp::dashcore::PubkeyHash::all_zeros())
        }
        CoreDestinationScript::ScriptHash => {
            Payload::ScriptHash(dash_sdk::dpp::dashcore::ScriptHash::all_zeros())
        }
    };
    dash_sdk::dpp::dashcore::Address::new(network, payload)
}

/// The fee a payment to `recipient` saves against the P2PKH output
/// `pooled_max_sendable` prices, at the rate the send builds with.
fn fee_saved_against_p2pkh(
    network: dash_sdk::dpp::dashcore::Network,
    recipient: &dash_sdk::dpp::dashcore::Address,
) -> u64 {
    let p2pkh = core_quote_recipient(network, CoreDestinationScript::PubkeyHash);
    crate::model::fee_estimation::core_output_script_fee_saved_duffs(
        p2pkh.script_pubkey().len(),
        recipient.script_pubkey().len(),
    )
}

/// The total a payment to `recipients` asks for, in duffs.
fn requested_duffs(recipients: &[(dash_sdk::dpp::dashcore::Address, u64)]) -> u64 {
    recipients
        .iter()
        .fold(0_u64, |total, (_, amount)| total.saturating_add(*amount))
}

/// Classify a failed pooled payment build of `requested` duffs. A shortfall
/// the dry run did not see (the wallet changed in between) keeps its balance
/// advice whenever upstream names the available figure. Upstream leaves the
/// required figure out when no unreserved UTXO is left; the requested amount
/// stands in for it, as in the dry run's mapping of the same case.
fn map_core_finalize_error(
    source: platform_wallet::error::PlatformWalletError,
    requested: u64,
) -> TaskError {
    match source {
        platform_wallet::error::PlatformWalletError::CorePooledInsufficientFunds {
            available: Some(available),
            required,
            ..
        } => TaskError::InsufficientFunds {
            available,
            required: required.unwrap_or(requested),
        },
        other => TaskError::WalletBackend {
            source: Arc::new(other),
        },
    }
}

/// Classify the wallet's refusals to build an asset lock without losing their
/// source, handing every other error to `other`. Every flow that builds or
/// resumes a lock maps these refusals here.
pub(super) fn map_asset_lock_refusal_or(
    source: platform_wallet::error::PlatformWalletError,
    other: impl FnOnce(platform_wallet::error::PlatformWalletError) -> TaskError,
) -> TaskError {
    use platform_wallet::error::PlatformWalletError as P;
    match source {
        P::PaymentAlreadyDispatched {
            held_lock: Some(_), ..
        } => TaskError::WalletPaymentFundingLockHeld {
            source: Box::new(source),
        },
        P::PaymentAlreadyDispatched {
            held_lock: None, ..
        } => TaskError::TransactionConfirmationUnknown {
            txid: None,
            source: Box::new(source),
        },
        P::RefusedBeforeDispatch { .. } => TaskError::WalletPaymentRefusedBeforeDispatch {
            source: Box::new(source),
        },
        platform_wallet::error::PlatformWalletError::AssetLockTooManyInputs {
            count, max, ..
        } => TaskError::AssetLockTransferTooManyInputs {
            count,
            max,
            source: Box::new(source),
        },
        // Only coins that are not final yet could fund the lock. Nothing was
        // built for the wire, and the same request works once they confirm.
        platform_wallet::error::PlatformWalletError::AssetLockFundsAwaitingFinality { waiting } => {
            TaskError::AssetLockFundsAwaitingConfirmation {
                waiting,
                source: Some(Box::new(source)),
            }
        }
        // The wallet's record shows the lock spent, or Platform refused it as
        // already consumed. Retrying the same lock cannot succeed; the record
        // is left as upstream keeps it.
        P::AssetLockAlreadyConsumed(_) => TaskError::AssetLockAlreadyConsumed {
            source: Some(Box::new(source)),
        },
        unrefused => other(unrefused),
    }
}

/// Classify an asset-lock build or resume refusal without losing its source.
pub(super) fn map_asset_lock_error(
    source: platform_wallet::error::PlatformWalletError,
) -> TaskError {
    map_asset_lock_refusal_or(source, |source| match source {
        // A tracked lock's transaction may already be on the network. The
        // generic envelope below says to retry; this outcome says to check.
        // No id is returned here, so there is nothing to watch.
        platform_wallet::error::PlatformWalletError::TransactionBroadcastUnconfirmed(_) => {
            TaskError::TransactionConfirmationUnknown {
                txid: None,
                source: Box::new(source),
            }
        }
        other => TaskError::WalletBackend {
            source: Arc::new(other),
        },
    })
}

/// Classify a broadcast failure from the payment path. Pure — unit-testable.
///
/// An ambiguous outcome gets its own [`TaskError::TransactionConfirmationUnknown`]
/// rather than the generic envelope: the payment may already be on the network,
/// and upstream deliberately keeps its inputs reserved so it cannot be sent
/// twice, so telling the user to retry would be both wrong and unactionable.
/// Input-limit refusals retain their typed guidance; other definitive failures
/// keep the generic envelope.
///
/// `txid` is the broadcast transaction's id when the caller holds it, so the UI
/// can watch that transaction for a late confirmation; `None` where the
/// transaction was assembled and sent inside an upstream orchestrator that
/// returns no id.
pub(super) fn map_core_broadcast_error(
    txid: Option<Txid>,
    source: platform_wallet::error::PlatformWalletError,
) -> TaskError {
    match source {
        platform_wallet::error::PlatformWalletError::TransactionBroadcastUnconfirmed(_) => {
            TaskError::TransactionConfirmationUnknown {
                txid,
                source: Box::new(source),
            }
        }
        other => map_asset_lock_error(other),
    }
}

#[cfg(test)]
mod asset_lock_quote_tests;

#[cfg(test)]
mod tests {
    use super::{
        AssetLockDryRun, AssetLockFundingPool, ChildIndex, MAX_MONEY, ProbeDeadline,
        address_funding_lock_eligible, asset_lock_builder_height, asset_lock_max_amount_from_pool,
        asset_lock_max_with_input_cap, dry_run_asset_lock_amount, map_core_broadcast_error,
        map_core_finalize_error, unbound_topup_lock_eligible,
    };
    use crate::backend_task::error::TaskError;
    use crate::model::fee_estimation::estimate_core_send_fee_duffs;
    use crate::model::spend_limit::CoreDestinationScript;
    use crate::wallet_backend::snapshot::DetWalletBalance;
    use dash_sdk::dpp::dashcore::ScriptBuf;
    use dash_sdk::dpp::dashcore::blockdata::transaction::special_transaction::TransactionPayload;
    use dash_sdk::dpp::dashcore::blockdata::transaction::special_transaction::asset_lock::AssetLockPayload;
    use dash_sdk::dpp::dashcore::{Address, Network, OutPoint, PublicKey, TxOut, Txid};
    use dash_sdk::dpp::key_wallet::Utxo;
    use dash_sdk::dpp::key_wallet::wallet::Wallet;
    use dash_sdk::dpp::key_wallet::wallet::initialization::WalletAccountCreationOptions;
    use dash_sdk::dpp::key_wallet::wallet::managed_wallet_info::ManagedWalletInfo;
    use dash_sdk::dpp::key_wallet::wallet::managed_wallet_info::coin_selection::SelectionStrategy;
    use dash_sdk::dpp::key_wallet::wallet::managed_wallet_info::transaction_builder::TransactionBuilder;
    use dash_sdk::dpp::key_wallet::wallet::managed_wallet_info::wallet_info_interface::WalletInfoInterface;

    /// key-wallet's standard-transaction input limit, for tests that price a
    /// single hand-funded account against the builder alone.
    const STANDARD_TRANSACTION_INPUT_CAP: usize = 500;

    /// A Max send folds its zero/dust remainder into the fee (DET #909,
    /// rust-dashcore #911).
    #[test]
    fn core_max_send_with_single_utxo_builds_without_change() {
        const BALANCE_DUFFS: u64 = 10_000_000;

        let address = Address::p2pkh(
            &PublicKey::from_slice(&[0x02; 33]).expect("valid compressed public key"),
            Network::Testnet,
        );
        let utxo = Utxo::new(
            OutPoint::new(Txid::all_zeros(), 0),
            TxOut {
                value: BALANCE_DUFFS,
                script_pubkey: address.script_pubkey(),
            },
            address.clone(),
            1,
            false,
        );
        // The balance less the pooled send fee the Max is priced with.
        let max_amount =
            BALANCE_DUFFS - estimate_core_send_fee_duffs(1, CoreDestinationScript::PubkeyHash);

        assert_eq!(max_amount, 9_999_808);
        let (transaction, fee, _no_reservation) = TransactionBuilder::new()
            .set_current_height(200)
            .set_selection_strategy(SelectionStrategy::LargestFirst)
            .add_inputs([utxo])
            .add_output(&address, max_amount)
            .set_change_address(address)
            .build_unsigned_reserved()
            .expect("a Max send must fold the zero/dust remainder into its fee");

        assert_eq!(transaction.output.len(), 1);
        assert_eq!(fee, BALANCE_DUFFS - max_amount);
    }

    /// A minimum deposit must cover the exact no-change fee, even when split
    /// across several payments.
    #[test]
    fn asset_lock_core_fee_estimate_covers_what_the_builder_charges() {
        use crate::model::fee_estimation::estimate_asset_lock_core_fee_duffs;
        const PAYMENT_DUFFS: u64 = 430_000;
        const CURRENT_HEIGHT: u32 = 200;

        for payments in [1, 2, 5] {
            let wallet =
                Wallet::new_random(Network::Testnet, WalletAccountCreationOptions::Default)
                    .expect("test wallet");
            let mut wallet_info =
                ManagedWalletInfo::from_wallet_with_name(&wallet, "Test".to_string(), 0);
            let account = wallet
                .get_bip44_account(ChildIndex::ZERO)
                .expect("BIP44 account");
            let managed_account = wallet_info
                .accounts
                .standard_bip44_accounts
                .get_mut(&ChildIndex::ZERO)
                .expect("managed BIP44 account");
            let funding_address = managed_account
                .next_receive_address(Some(&account.account_xpub))
                .expect("funding address");
            for index in 0..payments {
                let outpoint = OutPoint::new(Txid::from_byte_array([index as u8 + 1; 32]), 0);
                let mut utxo = Utxo::new(
                    outpoint,
                    TxOut {
                        value: PAYMENT_DUFFS,
                        script_pubkey: funding_address.script_pubkey(),
                    },
                    funding_address.clone(),
                    100,
                    false,
                );
                utxo.is_confirmed = true;
                managed_account.utxos.insert(outpoint, utxo);
            }

            let ceiling = asset_lock_max_amount_from_pool(&AssetLockFundingPool::for_account(
                managed_account,
                account,
                CURRENT_HEIGHT,
                STANDARD_TRANSACTION_INPUT_CAP,
            ))
            .expect("asset-lock maximum");
            let charged = PAYMENT_DUFFS * payments as u64 - ceiling;
            let estimate = estimate_asset_lock_core_fee_duffs(payments);
            assert_eq!(charged, estimate, "{payments} payments");
        }
    }

    /// The Core fee a send shows is the fee the pooled build charges when it
    /// sends the Max: the same pool (BIP44 and BIP32, not CoinJoin), the same
    /// rate, and no coin that costs more than it brings.
    #[test]
    fn core_send_fee_preview_is_what_the_pooled_build_charges_at_max() {
        use crate::model::fee_estimation::estimate_core_send_fee_duffs;
        const COIN_DUFFS: u64 = 700_000;
        const DUST_DUFFS: u64 = 100;
        const CURRENT_HEIGHT: u32 = 200;

        let wallet = Wallet::new_random(Network::Testnet, WalletAccountCreationOptions::Default)
            .expect("test wallet");
        let mut info = ManagedWalletInfo::from_wallet_with_name(&wallet, "Test".to_string(), 0);
        info.update_last_processed_height(CURRENT_HEIGHT);
        let bip44 = wallet
            .get_bip44_account(ChildIndex::ZERO)
            .expect("BIP44 account");
        let bip32 = wallet
            .accounts
            .standard_bip32_accounts
            .get(&ChildIndex::ZERO)
            .expect("BIP32 account");
        let coin = |address: Address, tag: u8, value: u64| {
            let outpoint = OutPoint::new(Txid::from_byte_array([tag; 32]), 0);
            let mut utxo = Utxo::new(
                outpoint,
                TxOut {
                    value,
                    script_pubkey: address.script_pubkey(),
                },
                address,
                100,
                false,
            );
            utxo.is_confirmed = true;
            (outpoint, utxo)
        };
        let bip44_managed = info
            .accounts
            .standard_bip44_accounts
            .get_mut(&ChildIndex::ZERO)
            .expect("managed BIP44 account");
        for (tag, value) in [(1, COIN_DUFFS), (2, COIN_DUFFS), (3, DUST_DUFFS)] {
            let address = bip44_managed
                .next_receive_address(Some(&bip44.account_xpub))
                .expect("BIP44 address");
            let (outpoint, utxo) = coin(address, tag, value);
            bip44_managed.utxos.insert(outpoint, utxo);
        }
        let bip32_managed = info
            .accounts
            .standard_bip32_accounts
            .get_mut(&ChildIndex::ZERO)
            .expect("managed BIP32 account");
        let address = bip32_managed
            .next_receive_address(Some(&bip32.account_xpub))
            .expect("BIP32 address");
        let (outpoint, utxo) = coin(address, 4, COIN_DUFFS);
        bip32_managed.utxos.insert(outpoint, utxo);
        // CoinJoin coins never fund a plain send; only its value matters here.
        let elsewhere = Address::p2pkh(
            &PublicKey::from_slice(&[0x02; 33]).expect("valid compressed public key"),
            Network::Testnet,
        );
        let (outpoint, utxo) = coin(elsewhere.clone(), 5, COIN_DUFFS);
        info.accounts
            .coinjoin_accounts
            .get_mut(&ChildIndex::ZERO)
            .expect("managed CoinJoin account")
            .utxos
            .insert(outpoint, utxo);

        let input_count = super::pooled_send_input_count(&wallet, &info);
        let preview = estimate_core_send_fee_duffs(input_count, CoreDestinationScript::PubkeyHash);
        let max = 3 * COIN_DUFFS - preview;

        let (inputs, charged) = pooled_build_charge(&wallet, &info, elsewhere, max);
        assert_eq!(inputs, 3, "BIP44 and BIP32 coins, no dust");
        assert_eq!(input_count, 3);
        assert_eq!(preview, charged, "the preview is the fee the build charges");
    }

    /// A Max the search settles on carries the fee its proven build charged.
    /// 699,360 duffs from one 700,000-duff coin leaves 414 duffs of change,
    /// which the build gives the miner: the fee is 640, not the 192 of the
    /// one-coin drain.
    #[test]
    fn core_send_max_search_keeps_the_fee_its_proven_build_charged() {
        const COIN_DUFFS: u64 = 700_000;
        const CURRENT_HEIGHT: u32 = 200;

        let wallet = Wallet::new_random(Network::Testnet, WalletAccountCreationOptions::Default)
            .expect("test wallet");
        let mut info = ManagedWalletInfo::from_wallet_with_name(&wallet, "Test".to_string(), 0);
        info.update_last_processed_height(CURRENT_HEIGHT);
        let bip44 = wallet
            .get_bip44_account(ChildIndex::ZERO)
            .expect("BIP44 account");
        let managed = info
            .accounts
            .standard_bip44_accounts
            .get_mut(&ChildIndex::ZERO)
            .expect("managed BIP44 account");
        let address = managed
            .next_receive_address(Some(&bip44.account_xpub))
            .expect("BIP44 address");
        let outpoint = OutPoint::new(Txid::from_byte_array(rand::random()), 0);
        let mut utxo = Utxo::new(
            outpoint,
            TxOut {
                value: COIN_DUFFS,
                script_pubkey: address.script_pubkey(),
            },
            address,
            100,
            false,
        );
        utxo.is_confirmed = true;
        managed.utxos.insert(outpoint, utxo);
        let recipient = payment_recipient();

        let deadline = super::ProbeDeadline::after(std::time::Duration::from_secs(30));
        let proven =
            super::largest_core_payment_at_most(&wallet, &info, &recipient, 699_360, &deadline);
        assert_eq!(proven, Ok(Some((699_360, 640))));
        let (_, charged) = pooled_build_charge(&wallet, &info, recipient.clone(), 699_360);
        assert_eq!(charged, 640);

        let spendable = super::pooled_spendable_coins(&wallet, &info, &recipient)
            .expect("the free coins are counted");
        assert_eq!(spendable, (1, COIN_DUFFS));
    }

    /// The Core Max for several recipients builds: with 253 P2PKH outputs
    /// the build also pays for the output count's three-byte encoding.
    #[test]
    fn core_max_for_several_recipients_builds_with_a_wide_output_count() {
        use crate::model::fee_estimation::{core_send_max_duffs, core_several_outputs_max_duffs};
        const COIN_DUFFS: u64 = 10_000_000;
        const CURRENT_HEIGHT: u32 = 200;
        const RECIPIENTS: usize = 253;

        let wallet = Wallet::new_random(Network::Testnet, WalletAccountCreationOptions::Default)
            .expect("test wallet");
        let mut info = ManagedWalletInfo::from_wallet_with_name(&wallet, "Test".to_string(), 0);
        info.update_last_processed_height(CURRENT_HEIGHT);
        let bip44 = wallet
            .get_bip44_account(ChildIndex::ZERO)
            .expect("BIP44 account");
        let managed = info
            .accounts
            .standard_bip44_accounts
            .get_mut(&ChildIndex::ZERO)
            .expect("managed BIP44 account");
        let address = managed
            .next_receive_address(Some(&bip44.account_xpub))
            .expect("BIP44 address");
        let outpoint = OutPoint::new(Txid::from_byte_array(rand::random()), 0);
        let mut utxo = Utxo::new(
            outpoint,
            TxOut {
                value: COIN_DUFFS,
                script_pubkey: address.script_pubkey(),
            },
            address,
            100,
            false,
        );
        utxo.is_confirmed = true;
        managed.utxos.insert(outpoint, utxo);

        let deadline = super::ProbeDeadline::after(std::time::Duration::from_secs(30));
        let (proven, fee) = super::largest_core_payment_at_most(
            &wallet,
            &info,
            &payment_recipient(),
            COIN_DUFFS,
            &deadline,
        )
        .expect("no builder error")
        .expect("a Max builds");
        let total = core_several_outputs_max_duffs(core_send_max_duffs(proven, fee), RECIPIENTS);
        let share = total / RECIPIENTS as u64;
        let recipients: Vec<_> = (0..RECIPIENTS)
            .map(|index| {
                let mut hash = [0u8; 20];
                hash[..2].copy_from_slice(&(index as u16).to_be_bytes());
                let address = Address::new(
                    Network::Testnet,
                    dash_sdk::dpp::dashcore::address::Payload::PubkeyHash(
                        dash_sdk::dpp::dashcore::PubkeyHash::from_byte_array(hash),
                    ),
                );
                let amount = if index == 0 {
                    total - share * (RECIPIENTS as u64 - 1)
                } else {
                    share
                };
                (address, amount)
            })
            .collect();
        super::dry_run_core_payment(&wallet, &info, &recipients)
            .expect("the several-recipient Max must build");
    }

    /// Refusals to fund an amount narrow the Core Max search: funds short of
    /// it, or more inputs than one transaction takes.
    #[test]
    fn core_max_search_narrows_past_funding_refusals() {
        use dash_sdk::dpp::key_wallet::wallet::managed_wallet_info::coin_selection::SelectionError;
        use dash_sdk::dpp::key_wallet::wallet::managed_wallet_info::transaction_builder::BuilderError;

        let deadline = super::ProbeDeadline::after(std::time::Duration::from_secs(30));
        let proven = super::largest_payment_at_most(1_000, &deadline, |amount| {
            super::core_payment_trial(match amount {
                701.. => Err(BuilderError::TooManyInputs {
                    count: 501,
                    max: 500,
                }),
                601.. => Err(BuilderError::CoinSelection(
                    SelectionError::InsufficientFunds {
                        available: 600,
                        required: amount,
                    },
                )),
                501.. => Err(BuilderError::InsufficientFunds {
                    available: 500,
                    required: amount,
                }),
                _ => Ok(10),
            })
        });
        assert_eq!(proven, Ok(Some((500, 10))));

        let nothing = super::largest_payment_at_most(1_000, &deadline, |_| {
            super::core_payment_trial(Err(BuilderError::CoinSelection(
                SelectionError::NoUtxosAvailable,
            )))
        });
        assert_eq!(nothing, Ok(None));
    }

    /// Any other builder error ends the Core Max search with that error,
    /// rather than counting as an amount too high.
    #[test]
    fn an_unexpected_builder_error_ends_the_core_max_search() {
        use dash_sdk::dpp::key_wallet::wallet::managed_wallet_info::transaction_builder::BuilderError;

        let deadline = super::ProbeDeadline::after(std::time::Duration::from_secs(30));
        let mut trials = 0;
        let outcome = super::largest_payment_at_most(1_000, &deadline, |amount| {
            trials += 1;
            super::core_payment_trial(if amount > 500 {
                Err(BuilderError::InsufficientFunds {
                    available: 500,
                    required: amount,
                })
            } else {
                Err(BuilderError::NoChangeAddress)
            })
        });
        assert_eq!(outcome, Err(BuilderError::NoChangeAddress));
        assert_eq!(trials, 2, "the search stops at the first unexpected error");
    }

    /// A Core Max search ended by an unexpected builder error fails as a
    /// retryable quote failure that keeps the error, never as funds held by
    /// another transaction.
    #[test]
    fn an_unexpected_builder_error_is_not_relabelled_held_by_pending_transaction() {
        use crate::backend_task::error::{SpendLimitQueryError, TaskError};
        use dash_sdk::dpp::key_wallet::wallet::managed_wallet_info::transaction_builder::BuilderError;

        let deadline = super::ProbeDeadline::after(std::time::Duration::from_secs(30));
        let outcome = super::largest_payment_at_most(1_000, &deadline, |_| {
            super::core_payment_trial(Err(BuilderError::InvalidData("unexpected".into())))
        })
        .map_err(super::core_send_search_failed)
        .and_then(|proven| {
            let (proven_duffs, _) = proven.unwrap_or_default();
            super::core_send_search_outcome(proven_duffs, deadline.timed_out())
        });
        match outcome {
            Err(TaskError::SpendLimitQueryFailed { source }) => assert!(
                matches!(
                    source.as_ref(),
                    SpendLimitQueryError::Build(BuilderError::InvalidData(_))
                ),
                "the builder error is kept: {source:?}"
            ),
            other => panic!("expected a retryable quote failure, got {other:?}"),
        }
    }

    /// One scratch funding set serves every probe of a search: each build pays
    /// change to the address a fresh pooled build would, charges the same fee,
    /// and leaves nothing reserved, however many builds run on it.
    #[test]
    fn pooled_scratch_builds_like_a_fresh_pooled_build_every_time() {
        const COIN_DUFFS: u64 = 700_000;
        const PAYMENT_DUFFS: u64 = 300_000;
        // Well past any address-pool gap limit.
        const BUILDS: usize = 64;

        let wallet = Wallet::new_random(Network::Testnet, WalletAccountCreationOptions::Default)
            .expect("test wallet");
        let mut info = ManagedWalletInfo::from_wallet_with_name(&wallet, "Test".to_string(), 0);
        info.update_last_processed_height(200);
        let bip44 = wallet
            .get_bip44_account(ChildIndex::ZERO)
            .expect("BIP44 account");
        let managed = info
            .accounts
            .standard_bip44_accounts
            .get_mut(&ChildIndex::ZERO)
            .expect("managed BIP44 account");
        let address = managed
            .next_receive_address(Some(&bip44.account_xpub))
            .expect("BIP44 address");
        let outpoint = OutPoint::new(Txid::from_byte_array(rand::random()), 0);
        let mut utxo = Utxo::new(
            outpoint,
            TxOut {
                value: COIN_DUFFS,
                script_pubkey: address.script_pubkey(),
            },
            address,
            100,
            false,
        );
        utxo.is_confirmed = true;
        managed.utxos.insert(outpoint, utxo);
        let payment = || super::core_payment_builder(&[(payment_recipient(), PAYMENT_DUFFS)]);
        // The reference is funded the ordinary way, change chosen by
        // `add_funding` itself, not through the scratch set.
        let (fresh, fresh_fee) = pooled_build(&wallet, &info, payment_recipient(), PAYMENT_DUFFS);

        let mut scratch = super::PooledScratch::new(&wallet, &info);
        for build in 0..BUILDS {
            let (transaction, fee) = scratch
                .dry_build(payment())
                .unwrap_or_else(|error| panic!("build {build} on the scratch set: {error:?}"));
            assert_eq!(fee, fresh_fee, "build {build}: fee");
            assert_eq!(
                transaction.output, fresh.output,
                "build {build}: outputs and change"
            );
        }
        // Every reservation was released: the coin still funds a real build.
        let (inputs, _) = pooled_build_charge(&wallet, &info, payment_recipient(), PAYMENT_DUFFS);
        assert_eq!(inputs, 1);
    }

    /// Build a payment of `amount` to `recipient` the way the pooled send
    /// funds it, release its reservation, and return how many coins it spent
    /// and the fee it charged.
    fn pooled_build_charge(
        wallet: &Wallet,
        info: &ManagedWalletInfo,
        recipient: Address,
        amount: u64,
    ) -> (usize, u64) {
        let (transaction, charged) = pooled_build(wallet, info, recipient, amount);
        (transaction.input.len(), charged)
    }

    /// [`pooled_build_charge`]'s build: fresh clones of the pooled accounts,
    /// each funding the payment through `add_funding`, which picks the change
    /// address; the reservation is released.
    fn pooled_build(
        wallet: &Wallet,
        info: &ManagedWalletInfo,
        recipient: Address,
        amount: u64,
    ) -> (dash_sdk::dpp::dashcore::Transaction, u64) {
        let mut pooled = super::pooled_funding_accounts(
            wallet,
            &info.accounts,
            &platform_wallet::SEND_FUNDING_SOURCES,
            ChildIndex::ZERO,
        );
        let mut builder = super::core_payment_builder(&[(recipient, amount)])
            .set_current_height(asset_lock_builder_height(info));
        for (managed, account) in pooled.iter_mut() {
            builder = builder.add_funding(managed, account);
        }
        let (transaction, charged, reservation) = builder
            .build_unsigned_reserved()
            .expect("the pooled build accepts the payment");
        if let Some(token) = reservation {
            for (managed, _) in &pooled {
                managed.release_reservation_if_owner(&transaction, token);
            }
        }
        (transaction, charged)
    }

    /// The fee a pooled Core payment shows is never below what the build
    /// charges: below the Max the build adds change, and at the Max to a
    /// P2SH script the fee and the Max add up to exactly the coins.
    #[test]
    fn core_payment_fee_preview_covers_what_the_pooled_build_charges() {
        use crate::model::fee_estimation::{
            estimate_core_payment_fee_duffs, estimate_core_send_fee_duffs,
        };
        const COIN_DUFFS: u64 = 700_000;
        const PAYMENT_DUFFS: u64 = 100_000;
        const CURRENT_HEIGHT: u32 = 200;

        let wallet = Wallet::new_random(Network::Testnet, WalletAccountCreationOptions::Default)
            .expect("test wallet");
        let mut info = ManagedWalletInfo::from_wallet_with_name(&wallet, "Test".to_string(), 0);
        info.update_last_processed_height(CURRENT_HEIGHT);
        let bip44 = wallet
            .get_bip44_account(ChildIndex::ZERO)
            .expect("BIP44 account");
        let managed = info
            .accounts
            .standard_bip44_accounts
            .get_mut(&ChildIndex::ZERO)
            .expect("managed BIP44 account");
        let address = managed
            .next_receive_address(Some(&bip44.account_xpub))
            .expect("BIP44 address");
        let outpoint = OutPoint::new(Txid::from_byte_array(rand::random()), 0);
        let mut utxo = Utxo::new(
            outpoint,
            TxOut {
                value: COIN_DUFFS,
                script_pubkey: address.script_pubkey(),
            },
            address,
            100,
            false,
        );
        utxo.is_confirmed = true;
        managed.utxos.insert(outpoint, utxo);
        let input_count = super::pooled_send_input_count(&wallet, &info);

        let p2pkh = Address::p2pkh(
            &PublicKey::from_slice(&[0x02; 33]).expect("valid compressed public key"),
            Network::Testnet,
        );
        let quote_for = |recipient: &Address| {
            let deadline = super::ProbeDeadline::after(std::time::Duration::from_secs(30));
            let (max, fee_at_max_duffs) = super::largest_core_payment_at_most(
                &wallet, &info, recipient, COIN_DUFFS, &deadline,
            )
            .expect("the search ends without a builder error")
            .expect("a Max builds");
            let (spendable_input_count, total) =
                super::pooled_spendable_coins(&wallet, &info, recipient).expect("coins counted");
            (
                max,
                crate::model::spend_limit::CoreSendQuoteFee {
                    fee_at_max_duffs,
                    spendable_input_count,
                    spendable_total_duffs: Some(total),
                },
            )
        };
        let preview = estimate_core_payment_fee_duffs(
            CoreDestinationScript::PubkeyHash,
            PAYMENT_DUFFS,
            Some(quote_for(&p2pkh)),
            input_count,
        );
        let (_, charged) = pooled_build_charge(&wallet, &info, p2pkh, PAYMENT_DUFFS);
        assert_eq!(charged, 226, "one coin, one payment and change");
        assert!(charged <= preview, "charged {charged}, shown {preview}");

        let p2sh = Address::new(
            Network::Testnet,
            dash_sdk::dpp::dashcore::address::Payload::ScriptHash(
                dash_sdk::dpp::dashcore::ScriptHash::from_byte_array(rand::random()),
            ),
        );
        let (max, quote) = quote_for(&p2sh);
        assert_eq!(
            max,
            COIN_DUFFS
                - estimate_core_send_fee_duffs(input_count, CoreDestinationScript::ScriptHash)
        );
        let preview = estimate_core_payment_fee_duffs(
            CoreDestinationScript::ScriptHash,
            max,
            Some((max, quote)),
            input_count,
        );
        let (_, charged) = pooled_build_charge(&wallet, &info, p2sh, max);
        assert_eq!(
            charged, preview,
            "at the P2SH Max the preview is the fee charged"
        );
        assert_eq!(
            max + preview,
            COIN_DUFFS,
            "the P2SH Max and its fee are the coins"
        );
    }

    /// A credit output script as long as the P2PKH one a real asset lock pays
    /// to. The builder sizes the asset-lock payload, and so its fee, from the
    /// actual credit outputs, so a shorter script would make the fee cheaper
    /// than in production and let a larger amount build.
    fn credit_output_script() -> ScriptBuf {
        ScriptBuf::from_bytes(vec![0; 25])
    }

    #[test]
    fn asset_lock_max_excludes_unconfirmed_funds_counted_by_snapshot() {
        const CONFIRMED_DUFFS: u64 = 1_000_000;
        const UNCONFIRMED_DUFFS: u64 = 5_000_000;
        const CURRENT_HEIGHT: u32 = 200;

        let wallet = Wallet::new_random(Network::Testnet, WalletAccountCreationOptions::Default)
            .expect("test wallet");
        let mut wallet_info =
            ManagedWalletInfo::from_wallet_with_name(&wallet, "Test".to_string(), 0);
        let account = wallet
            .get_bip44_account(ChildIndex::ZERO)
            .expect("BIP44 account");
        let managed_account = wallet_info
            .accounts
            .standard_bip44_accounts
            .get_mut(&ChildIndex::ZERO)
            .expect("managed BIP44 account");
        let funding_address = managed_account
            .next_receive_address(Some(&account.account_xpub))
            .expect("funding address");

        for (txid_byte, value, is_confirmed) in [
            (0x11, CONFIRMED_DUFFS, true),
            (0x22, UNCONFIRMED_DUFFS, false),
        ] {
            let outpoint = OutPoint::new(Txid::from_byte_array([txid_byte; 32]), 0);
            let mut utxo = Utxo::new(
                outpoint,
                TxOut {
                    value,
                    script_pubkey: funding_address.script_pubkey(),
                },
                funding_address.clone(),
                100,
                false,
            );
            utxo.is_confirmed = is_confirmed;
            managed_account.utxos.insert(outpoint, utxo);
        }

        let snapshot_balance = DetWalletBalance {
            confirmed: CONFIRMED_DUFFS,
            unconfirmed: UNCONFIRMED_DUFFS,
            total: CONFIRMED_DUFFS + UNCONFIRMED_DUFFS,
        };
        let max_amount = asset_lock_max_amount_from_pool(&AssetLockFundingPool::for_account(
            managed_account,
            account,
            CURRENT_HEIGHT,
            STANDARD_TRANSACTION_INPUT_CAP,
        ))
        .expect("asset-lock maximum");

        assert!(
            max_amount > 0,
            "the confirmed output must still provide a usable asset-lock Max"
        );
        assert!(
            max_amount < snapshot_balance.spendable(),
            "Max must exclude the unconfirmed output that the asset-lock builder rejects"
        );

        let mut dry_run_account = managed_account.clone();
        let (transaction, _, reservation) = TransactionBuilder::new()
            .set_fee_rate(platform_wallet::core_fee_rate())
            .set_current_height(CURRENT_HEIGHT)
            .set_special_payload(TransactionPayload::AssetLockPayloadType(
                AssetLockPayload::new(vec![TxOut {
                    value: max_amount,
                    script_pubkey: credit_output_script(),
                }]),
            ))
            .add_funding(&mut dry_run_account, account)
            .require_final_inputs()
            .build_unsigned_reserved()
            .expect("quoted Max must build through the real asset-lock selector");
        if let Some(token) = reservation {
            dry_run_account.release_reservation_if_owner(&transaction, token);
        }

        let mut one_over_account = managed_account.clone();
        let one_over = TransactionBuilder::new()
            .set_fee_rate(platform_wallet::core_fee_rate())
            .set_current_height(CURRENT_HEIGHT)
            .set_special_payload(TransactionPayload::AssetLockPayloadType(
                AssetLockPayload::new(vec![TxOut {
                    value: max_amount + 1,
                    script_pubkey: credit_output_script(),
                }]),
            ))
            .add_funding(&mut one_over_account, account)
            .require_final_inputs()
            .build_unsigned_reserved();
        assert!(
            one_over.is_err(),
            "one duff above the quoted Max must fail through the real selector"
        );

        let mut overshoot_account = managed_account.clone();
        let overshoot = TransactionBuilder::new()
            .set_fee_rate(platform_wallet::core_fee_rate())
            .set_current_height(CURRENT_HEIGHT)
            .set_special_payload(TransactionPayload::AssetLockPayloadType(
                AssetLockPayload::new(vec![TxOut {
                    value: snapshot_balance.spendable(),
                    script_pubkey: credit_output_script(),
                }]),
            ))
            .add_funding(&mut overshoot_account, account)
            .require_final_inputs()
            .build_unsigned_reserved();
        assert!(
            overshoot.is_err(),
            "the display-only snapshot amount must reproduce the builder rejection"
        );

        // An amount the confirmed coin cannot fund but the pending one could is
        // unbuildable now, not a failed probe. The input-capped search probes
        // such amounts, between the Max and the confirmed total, and must land
        // on the same Max.
        let pool = AssetLockFundingPool::for_account(
            managed_account,
            account,
            CURRENT_HEIGHT,
            STANDARD_TRANSACTION_INPUT_CAP,
        );
        let above_max = dry_run_asset_lock_amount(&pool, CONFIRMED_DUFFS);
        assert!(
            matches!(
                above_max,
                Ok(AssetLockDryRun::AwaitingFinality {
                    waiting: UNCONFIRMED_DUFFS
                })
            ),
            "an amount only the pending coin could cover must be reported as awaiting finality"
        );
        assert_eq!(
            asset_lock_max_with_input_cap(
                &pool,
                STANDARD_TRANSACTION_INPUT_CAP,
                &ProbeDeadline::unbounded()
            )
            .expect("input-capped maximum"),
            max_amount,
            "probes that need the pending coin must narrow the search, not abort it"
        );
    }

    #[test]
    fn asset_lock_max_uses_an_in_cap_subset_when_the_wallet_has_too_many_utxos() {
        const CURRENT_HEIGHT: u32 = 200;
        const INPUT_CAP: usize = 500;
        const LARGE_UTXO_COUNT: usize = INPUT_CAP - 1;
        const SMALL_UTXO_COUNT: usize = 17;
        const UTXO_COUNT: usize = LARGE_UTXO_COUNT + SMALL_UTXO_COUNT;
        const ASSET_LOCK_BASE_SIZE: usize = 115;

        // Match upstream exact-match sizing so the MAX+1 seed deterministically
        // selects every UTXO and returns `TooManyInputs`.
        let seed_probe_fee = platform_wallet::core_fee_rate()
            .calculate_fee(ASSET_LOCK_BASE_SIZE + 148 * (UTXO_COUNT + 1));
        let total_value = MAX_MONEY + 1 + seed_probe_fee;
        let small_values: Vec<u64> = (0..SMALL_UTXO_COUNT)
            .rev()
            .map(|power| 1_u64 << power)
            .collect();
        let large_total = total_value - small_values.iter().sum::<u64>();
        let base_utxo_duffs = large_total / LARGE_UTXO_COUNT as u64;
        let larger_utxos = large_total % LARGE_UTXO_COUNT as u64;

        let wallet = Wallet::new_random(Network::Testnet, WalletAccountCreationOptions::Default)
            .expect("test wallet");
        let mut wallet_info =
            ManagedWalletInfo::from_wallet_with_name(&wallet, "Test".to_string(), 0);
        let account = wallet
            .get_bip44_account(ChildIndex::ZERO)
            .expect("BIP44 account");
        let managed_account = wallet_info
            .accounts
            .standard_bip44_accounts
            .get_mut(&ChildIndex::ZERO)
            .expect("managed BIP44 account");
        let funding_address = managed_account
            .next_receive_address(Some(&account.account_xpub))
            .expect("funding address");

        let values = (0..LARGE_UTXO_COUNT)
            .map(|index| base_utxo_duffs + u64::from((index as u64) < larger_utxos))
            .chain(small_values);
        for (index, value) in values.enumerate() {
            let txid = Txid::from_byte_array([index as u8; 32]);
            let outpoint = OutPoint::new(txid, index as u32);
            let mut utxo = Utxo::new(
                outpoint,
                TxOut {
                    value,
                    script_pubkey: funding_address.script_pubkey(),
                },
                funding_address.clone(),
                100,
                false,
            );
            utxo.is_confirmed = true;
            managed_account.utxos.insert(outpoint, utxo);
        }

        let max_amount = asset_lock_max_amount_from_pool(&AssetLockFundingPool::for_account(
            managed_account,
            account,
            CURRENT_HEIGHT,
            STANDARD_TRANSACTION_INPUT_CAP,
        ))
        .expect("asset-lock maximum");
        assert!(
            max_amount > base_utxo_duffs,
            "Max must use a real in-cap subset instead of collapsing to zero"
        );

        let mut dry_run_account = managed_account.clone();
        let (transaction, _, reservation) = TransactionBuilder::new()
            .set_fee_rate(platform_wallet::core_fee_rate())
            .set_current_height(CURRENT_HEIGHT)
            .set_special_payload(TransactionPayload::AssetLockPayloadType(
                AssetLockPayload::new(vec![TxOut {
                    value: max_amount,
                    script_pubkey: credit_output_script(),
                }]),
            ))
            .add_funding(&mut dry_run_account, account)
            .require_final_inputs()
            .build_unsigned_reserved()
            .expect("quoted Max must build from an in-cap subset");
        assert!(
            transaction.input.len() <= INPUT_CAP,
            "the achievable quote must respect the builder's input cap"
        );
        if let Some(token) = reservation {
            dry_run_account.release_reservation_if_owner(&transaction, token);
        }

        let mut one_over_account = managed_account.clone();
        let one_over = TransactionBuilder::new()
            .set_fee_rate(platform_wallet::core_fee_rate())
            .set_current_height(CURRENT_HEIGHT)
            .set_special_payload(TransactionPayload::AssetLockPayloadType(
                AssetLockPayload::new(vec![TxOut {
                    value: max_amount + 1,
                    script_pubkey: credit_output_script(),
                }]),
            ))
            .add_funding(&mut one_over_account, account)
            .require_final_inputs()
            .build_unsigned_reserved();
        assert!(
            one_over.is_err(),
            "one duff above the quote must exceed the achievable in-cap subset"
        );
    }

    #[test]
    fn asset_lock_max_uses_last_processed_height_when_sync_watermarks_diverge() {
        let wallet = Wallet::new_random(Network::Testnet, WalletAccountCreationOptions::Default)
            .expect("test wallet");
        let mut wallet_info =
            ManagedWalletInfo::from_wallet_with_name(&wallet, "Test".to_string(), 0);
        wallet_info.update_last_processed_height(200);
        wallet_info.update_synced_height(300);

        assert_eq!(wallet_info.last_processed_height(), 200);
        assert_eq!(wallet_info.synced_height(), 300);
        assert_eq!(
            asset_lock_builder_height(&wallet_info),
            wallet_info.last_processed_height(),
            "the Max probe must use the same block-processed watermark as the real asset-lock builder"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn asset_lock_max_probe_waits_for_wallet_manager_write_lock() {
        use crate::backend_task::TaskResult;
        use crate::context::test_support::test_app_context;
        use crate::utils::egui_mpsc::SenderAsync;
        use std::sync::Arc;
        use std::time::Duration;

        let temp_dir = tempfile::tempdir().expect("temp dir");
        let app_context = test_app_context(temp_dir.path());
        let (sender, _receiver) = tokio::sync::mpsc::channel::<TaskResult>(16);
        app_context
            .ensure_wallet_backend(SenderAsync::new(sender, app_context.egui_ctx().clone()))
            .await
            .expect("wallet backend");
        let backend = app_context.wallet_backend().expect("wired backend");

        let seed = crate::test_support::keys::seed();
        let wallet = crate::model::wallet::Wallet::new_from_seed(
            seed,
            Network::Testnet,
            Some("Probe lock test".to_string()),
            None,
        )
        .expect("DET wallet");
        let seed_hash = wallet.seed_hash();
        backend
            .register_wallet_from_seed(&seed_hash, &seed, None)
            .await
            .expect("register wallet");

        let platform_wallet = backend
            .resolve_wallet(&seed_hash)
            .await
            .expect("platform wallet");
        let read_guard = platform_wallet.wallet_manager().read().await;
        let probe_backend = Arc::clone(&backend);
        let mut probe =
            tokio::spawn(async move { probe_backend.asset_lock_max_amount(&seed_hash).await });

        assert!(
            tokio::time::timeout(Duration::from_millis(250), &mut probe)
                .await
                .is_err(),
            "the probe must wait for exclusive wallet-manager access"
        );

        drop(read_guard);
        let amount = tokio::time::timeout(Duration::from_secs(5), probe)
            .await
            .expect("probe completes after read guard drops")
            .expect("probe task")
            .expect("asset-lock maximum");
        assert_eq!(
            amount.amount_duffs, 0,
            "an empty wallet has no asset-lock maximum"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn asset_lock_max_probe_deadline_bounds_the_wallet_manager_write_lock() {
        use crate::backend_task::TaskResult;
        use crate::context::test_support::test_app_context;
        use crate::utils::egui_mpsc::SenderAsync;
        use std::time::Duration;

        let temp_dir = tempfile::tempdir().expect("temp dir");
        let app_context = test_app_context(temp_dir.path());
        let (sender, _receiver) = tokio::sync::mpsc::channel::<TaskResult>(16);
        app_context
            .ensure_wallet_backend(SenderAsync::new(sender, app_context.egui_ctx().clone()))
            .await
            .expect("wallet backend");
        let backend = app_context.wallet_backend().expect("wired backend");

        let seed = crate::test_support::keys::seed();
        let wallet = crate::model::wallet::Wallet::new_from_seed(
            seed,
            Network::Testnet,
            Some("Probe timeout test".to_string()),
            None,
        )
        .expect("DET wallet");
        let seed_hash = wallet.seed_hash();
        backend
            .register_wallet_from_seed(&seed_hash, &seed, None)
            .await
            .expect("register wallet");

        let quote = backend
            .asset_lock_max_amount_with_timeout(&seed_hash, Duration::ZERO)
            .await
            .expect("deadline returns a conservative quote");
        assert!(
            quote.is_partial,
            "an expired search must be tagged as partial"
        );

        let platform_wallet = backend
            .resolve_wallet(&seed_hash)
            .await
            .expect("platform wallet");
        let _write_guard = tokio::time::timeout(
            Duration::from_secs(1),
            platform_wallet.wallet_manager().write(),
        )
        .await
        .expect("the expired probe must release its exclusive lock");
    }

    /// Companion to the search-phase deadline test above: the UTXO-composition
    /// observation that runs before the search must obey the same budget, so a
    /// wallet with many eligible UTXOs cannot hold the process-global
    /// wallet-manager write lock through unbounded builder batches.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn asset_lock_probe_deadline_bounds_the_observation_phase() {
        use crate::backend_task::TaskResult;
        use crate::context::test_support::test_app_context;
        use crate::utils::egui_mpsc::SenderAsync;
        use crate::wallet_backend::AssetLockInputState;
        use std::time::Duration;

        // Two observation batches' worth of eligible UTXOs.
        const UTXO_COUNT: u32 = 501;

        let temp_dir = tempfile::tempdir().expect("temp dir");
        let app_context = test_app_context(temp_dir.path());
        let (sender, _receiver) = tokio::sync::mpsc::channel::<TaskResult>(16);
        app_context
            .ensure_wallet_backend(SenderAsync::new(sender, app_context.egui_ctx().clone()))
            .await
            .expect("wallet backend");
        let backend = app_context.wallet_backend().expect("wired backend");

        let seed = crate::test_support::keys::seed();
        let wallet = crate::model::wallet::Wallet::new_from_seed(
            seed,
            Network::Testnet,
            Some("Observation deadline test".to_string()),
            None,
        )
        .expect("DET wallet");
        let seed_hash = wallet.seed_hash();
        backend
            .register_wallet_from_seed(&seed_hash, &seed, None)
            .await
            .expect("register wallet");
        let platform_wallet = backend
            .resolve_wallet(&seed_hash)
            .await
            .expect("platform wallet");
        let wallet_id = platform_wallet.wallet_id();

        {
            let mut manager = platform_wallet.wallet_manager().write().await;
            let account = manager
                .get_wallet_and_info(&wallet_id)
                .and_then(|(key_wallet, _)| key_wallet.get_bip44_account(ChildIndex::ZERO))
                .expect("BIP44 account")
                .clone();
            let info = manager
                .get_wallet_info_mut(&wallet_id)
                .expect("wallet info");
            info.core_wallet.update_last_processed_height(200);
            let managed_account = info
                .core_wallet
                .accounts
                .standard_bip44_accounts
                .get_mut(&ChildIndex::ZERO)
                .expect("managed account");
            let funding_address = managed_account
                .next_receive_address(Some(&account.account_xpub))
                .expect("funding address");
            for index in 0..UTXO_COUNT {
                let outpoint = OutPoint::new(Txid::from_byte_array([index as u8; 32]), index);
                let mut utxo = Utxo::new(
                    outpoint,
                    TxOut {
                        value: 100_000,
                        script_pubkey: funding_address.script_pubkey(),
                    },
                    funding_address.clone(),
                    100,
                    false,
                );
                utxo.is_confirmed = true;
                managed_account.utxos.insert(outpoint, utxo);
            }
        }

        let quote = backend
            .asset_lock_max_amount_with_timeout(&seed_hash, Duration::ZERO)
            .await
            .expect("an exhausted budget still returns a conservative quote");
        assert!(
            quote.is_partial,
            "an observation stopped by the deadline must be tagged as partial"
        );
        assert_eq!(
            quote.amount_duffs, 0,
            "no amount was proven buildable within the budget"
        );
        assert_eq!(
            quote.observed_inputs,
            AssetLockInputState::default(),
            "an expired budget must abort the observation instead of running builder batches"
        );

        let _write_guard = tokio::time::timeout(
            Duration::from_secs(1),
            platform_wallet.wallet_manager().write(),
        )
        .await
        .expect("the expired observation must release its exclusive lock");
    }

    /// Only an index-less lock may fund an identity outside this wallet: an
    /// index-bound lock is reserved for this wallet's own identity at that
    /// index, an invitation voucher's key is already in the invitee's hands,
    /// and an untracked outpoint is not this wallet's to spend.
    #[test]
    fn only_an_index_less_lock_can_fund_a_foreign_identity_top_up() {
        use platform_wallet::AssetLockFundingType as F;
        use platform_wallet::wallet::asset_lock::tracked::AssetLockStatus;

        unbound_topup_lock_eligible(Some((
            F::IdentityTopUpNotBound,
            &AssetLockStatus::InstantSendLocked,
        )))
        .expect("an index-less lock funds a foreign top-up");

        for funding_type in [
            F::IdentityTopUp,
            F::IdentityRegistration,
            F::IdentityInvitation,
            F::AssetLockAddressTopUp,
        ] {
            let err = unbound_topup_lock_eligible(Some((
                funding_type,
                &AssetLockStatus::InstantSendLocked,
            )))
            .expect_err("a lock bound to another role must be refused");
            assert!(
                matches!(err, TaskError::AssetLockNotEligibleForTopUp),
                "expected AssetLockNotEligibleForTopUp for {funding_type:?}, got: {err:?}"
            );
        }

        let err = unbound_topup_lock_eligible(None)
            .expect_err("an outpoint this wallet does not track must be refused");
        assert!(
            matches!(err, TaskError::AssetLockNotEligibleForTopUp),
            "expected AssetLockNotEligibleForTopUp, got: {err:?}"
        );
    }

    /// A spent lock is refused with its own message: retrying it would only
    /// earn Platform's "already consumed" rejection.
    #[test]
    fn an_already_spent_lock_is_refused_before_submission() {
        use platform_wallet::AssetLockFundingType as F;
        use platform_wallet::wallet::asset_lock::tracked::AssetLockStatus;

        let err = unbound_topup_lock_eligible(Some((
            F::IdentityTopUpNotBound,
            &AssetLockStatus::Consumed,
        )))
        .expect_err("a consumed lock must be refused");
        assert!(
            matches!(err, TaskError::AssetLockAlreadyUsed),
            "expected AssetLockAlreadyUsed, got: {err:?}"
        );
    }

    /// Funding a Platform address outside the pool takes any lock this wallet
    /// built for itself, but never an invitation voucher (its key is in the
    /// invitee's hands), a shielded lock, a used lock or an untracked outpoint.
    #[test]
    fn address_funding_refuses_reserved_used_and_untracked_locks() {
        use platform_wallet::AssetLockFundingType as F;
        use platform_wallet::wallet::asset_lock::tracked::AssetLockStatus as S;
        // A proofless lock is admitted too: the resume completes or bounds it.
        for status in [
            S::Built,
            S::Broadcast,
            S::InstantSendLocked,
            S::ChainLocked,
            S::RecoveredFromChain,
        ] {
            address_funding_lock_eligible(Some((F::AssetLockAddressTopUp, &status)))
                .expect("an address-funding lock can fund an address");
        }
        for funding_type in [
            F::IdentityRegistration,
            F::IdentityTopUp,
            F::IdentityTopUpNotBound,
            F::IdentityInvitation,
            F::AssetLockShieldedAddressTopUp,
        ] {
            let err = address_funding_lock_eligible(Some((funding_type, &S::ChainLocked)))
                .expect_err("a lock built for another role must be refused");
            assert!(
                matches!(err, TaskError::AssetLockNotEligibleForAddressFunding { .. }),
                "{funding_type:?}: got {err:?}"
            );
        }
        for status in [S::Consumed, S::DrainCompleted] {
            let err = address_funding_lock_eligible(Some((F::AssetLockAddressTopUp, &status)))
                .expect_err("a used lock must be refused");
            assert!(
                matches!(err, TaskError::AssetLockAlreadyConsumed { .. }),
                "{status:?}: got {err:?}"
            );
            assert!(
                std::error::Error::source(&err).is_none(),
                "the wallet's own check has no upstream error to attach"
            );
        }
        assert!(matches!(
            address_funding_lock_eligible(None),
            Err(TaskError::AssetLockAddressNotFound)
        ));
    }

    /// Put `lock` in the upstream wallet's tracked set, as a build or a
    /// restore scan would.
    async fn track_lock(
        wallet: &platform_wallet::PlatformWallet,
        lock: platform_wallet::wallet::asset_lock::tracked::TrackedAssetLock,
    ) {
        let mut manager = wallet.wallet_manager().write().await;
        manager
            .get_wallet_info_mut(&wallet.wallet_id())
            .expect("registered wallet info")
            .tracked_asset_locks
            .insert(lock.out_point, lock);
    }

    /// A reserved or used lock is refused before the seed is opened, so
    /// nothing is signed or submitted. The test vault holds no seed: reaching
    /// the secret session would fail with a different error.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn address_funding_refuses_reserved_and_used_locks_before_signing() {
        use platform_wallet::AssetLockFundingType as F;
        use platform_wallet::wallet::asset_lock::tracked::AssetLockStatus;

        let (_dir, _ctx, backend, seed_hash, wallet) = backend_with_registered_wallet().await;
        let det_wallet = crate::model::wallet::Wallet::new_from_seed(
            rand::random(),
            Network::Testnet,
            None,
            None,
        )
        .expect("DET wallet");
        let path_index =
            crate::wallet_backend::PlatformPathIndex::from_wallet(&det_wallet, Network::Testnet);
        for (txid_byte, funding_type, status) in [
            (1, F::IdentityInvitation, AssetLockStatus::ChainLocked),
            (
                2,
                F::AssetLockShieldedAddressTopUp,
                AssetLockStatus::ChainLocked,
            ),
            (3, F::AssetLockAddressTopUp, AssetLockStatus::Consumed),
        ] {
            let mut lock = crate::model::asset_lock::confirmed_funding_for_test(txid_byte, 200_000);
            lock.funding_type = funding_type;
            lock.status = status;
            let out_point = lock.out_point;
            track_lock(&wallet, lock).await;

            let outputs = std::collections::BTreeMap::from([(
                dash_sdk::dpp::address_funds::PlatformAddress::P2pkh([9; 20]),
                None,
            )]);
            let err = backend
                .fund_platform_addresses_from_tracked_lock(
                    &seed_hash,
                    out_point,
                    outputs,
                    &path_index,
                )
                .await
                .expect_err("the lock must be refused");
            assert!(
                matches!(
                    err,
                    TaskError::AssetLockNotEligibleForAddressFunding { .. }
                        | TaskError::AssetLockAlreadyConsumed { .. }
                ),
                "{funding_type:?}: expected a refusal before signing, got {err:?}"
            );
        }

        // A proofless address-funding lock passes the check and goes on to the
        // resume, inside the secret session this unseeded vault cannot open.
        let mut proofless = crate::model::asset_lock::confirmed_funding_for_test(4, 200_000);
        proofless.funding_type = F::AssetLockAddressTopUp;
        proofless.status = AssetLockStatus::Built;
        proofless.proof = None;
        let out_point = proofless.out_point;
        track_lock(&wallet, proofless).await;
        let outputs = std::collections::BTreeMap::from([(
            dash_sdk::dpp::address_funds::PlatformAddress::P2pkh([9; 20]),
            None,
        )]);
        let err = backend
            .fund_platform_addresses_from_tracked_lock(&seed_hash, out_point, outputs, &path_index)
            .await
            .expect_err("the unseeded vault stops the resume");
        assert!(
            matches!(err, TaskError::SecretSeamMissing),
            "a proofless lock must reach the resume step, got {err:?}"
        );
    }

    /// The credit key comes from the lock's funding account in the wallet,
    /// even when DET's address cache never saw the credit address, which is
    /// where the old lookup failed.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn tracked_lock_key_resolves_without_the_address_cache() {
        use dash_sdk::dpp::key_wallet::managed_account::managed_account_trait::ManagedAccountTrait;
        use platform_wallet::AssetLockFundingType as F;

        let seed: [u8; 64] = rand::random();
        let (_dir, _ctx, backend, seed_hash, wallet) = backend_with_registered_seed(seed).await;
        let credit_address = {
            let manager = wallet.wallet_manager().read().await;
            manager
                .get_wallet_info(&wallet.wallet_id())
                .expect("registered wallet info")
                .core_wallet
                .accounts
                .asset_lock_address_topup
                .as_ref()
                .expect("address funding account")
                .all_addresses()
                .into_iter()
                .next()
                .expect("a pre-generated funding address")
        };
        let mut lock = crate::model::asset_lock::confirmed_funding_for_test(4, 200_000);
        lock.funding_type = F::AssetLockAddressTopUp;
        lock.transaction.special_transaction_payload =
            Some(TransactionPayload::AssetLockPayloadType(AssetLockPayload {
                version: 1,
                credit_outputs: vec![TxOut {
                    value: 200_000,
                    script_pubkey: credit_address.script_pubkey(),
                }],
            }));
        let out_point = lock.out_point;
        track_lock(&wallet, lock).await;

        let det_wallet =
            crate::model::wallet::Wallet::new_from_seed(seed, Network::Testnet, None, None)
                .expect("DET wallet");
        assert!(
            det_wallet
                .private_key_for_address_with_seed(&seed, &credit_address, Network::Testnet)
                .expect("cache lookup")
                .is_none(),
            "precondition: DET's address cache does not know the credit address"
        );

        let held = zeroize::Zeroizing::new(seed);
        let (_proof, private_key) = backend
            .resume_tracked_lock_credit_key(
                &seed_hash,
                out_point,
                crate::wallet_backend::SecretPlaintext::HdSeed(&held),
            )
            .await
            .expect("the wallet resolves the credit key");
        assert_eq!(
            Address::p2pkh(&private_key.public_key(), Network::Testnet),
            credit_address,
            "the derived key must own the credit output"
        );
    }

    /// A send whose broadcast outcome is ambiguous must not be reported with
    /// the generic wallet-backend message, which tells the user to retry: the
    /// payment may already be on the network, and upstream keeps its inputs
    /// reserved so it must not be sent a second time.
    #[test]
    fn an_ambiguous_broadcast_does_not_ask_the_user_to_retry() {
        let err = map_core_broadcast_error(
            None,
            platform_wallet::error::PlatformWalletError::TransactionBroadcastUnconfirmed(
                "peer timed out after send".to_string(),
            ),
        );
        assert!(
            matches!(err, TaskError::TransactionConfirmationUnknown { .. }),
            "expected TransactionConfirmationUnknown, got: {err:?}"
        );
    }

    /// An unambiguous broadcast rejection keeps the generic envelope — the
    /// carve-out above must not swallow the ordinary failure path.
    #[test]
    fn a_definitive_broadcast_rejection_keeps_the_generic_envelope() {
        let err = map_core_broadcast_error(
            None,
            platform_wallet::error::PlatformWalletError::TransactionBroadcast(
                "rejected by peer".to_string(),
            ),
        );
        assert!(
            matches!(err, TaskError::WalletBackend { .. }),
            "expected WalletBackend, got: {err:?}"
        );
    }

    /// The in-limbo payment's id has to survive the classification, or nothing
    /// downstream can tell whether that transaction ever landed — the user is
    /// left to reconcile a funds movement by hand.
    #[test]
    fn map_core_broadcast_error_carries_the_txid_of_an_ambiguous_send() {
        let sent = Txid::from_byte_array([7u8; 32]);
        let err = map_core_broadcast_error(
            Some(sent),
            platform_wallet::error::PlatformWalletError::TransactionBroadcastUnconfirmed(
                "peer timed out after send".to_string(),
            ),
        );
        assert!(
            matches!(
                err,
                TaskError::TransactionConfirmationUnknown {
                    txid: Some(seen),
                    ..
                } if seen == sent
            ),
            "expected the broadcast txid to reach the error, got: {err:?}"
        );
    }

    /// A definitive rejection must not smuggle the txid into an envelope that
    /// invites a resend: those inputs are released, so there is nothing to
    /// watch and a retry is the correct advice.
    #[test]
    fn map_core_broadcast_error_drops_the_txid_on_a_definitive_rejection() {
        let err = map_core_broadcast_error(
            Some(Txid::from_byte_array([7u8; 32])),
            platform_wallet::error::PlatformWalletError::TransactionBroadcast(
                "rejected by peer".to_string(),
            ),
        );
        assert!(
            matches!(err, TaskError::WalletBackend { .. }),
            "expected WalletBackend, got: {err:?}"
        );
    }

    /// Upstream reports a pooled build that found no unreserved UTXO as a
    /// shortfall with no required figure. It keeps its balance advice, with
    /// the requested amount as the figure needed, as the dry run gives it.
    #[test]
    fn a_finalize_with_no_utxos_left_keeps_the_balance_advice() {
        let err = map_core_finalize_error(
            platform_wallet::error::PlatformWalletError::CorePooledInsufficientFunds {
                sources: platform_wallet::SEND_FUNDING_SOURCES.to_vec(),
                available: Some(0),
                required: None,
            },
            250_000,
        );
        assert!(
            matches!(
                err,
                TaskError::InsufficientFunds {
                    available: 0,
                    required: 250_000,
                }
            ),
            "expected InsufficientFunds for the requested amount, got: {err:?}"
        );
    }

    /// A test backend with no wallet registered yet.
    pub(super) async fn backend_without_wallets() -> (
        tempfile::TempDir,
        std::sync::Arc<crate::context::AppContext>,
        std::sync::Arc<crate::wallet_backend::WalletBackend>,
    ) {
        use crate::app::TaskResult;
        use crate::context::test_support::test_app_context;
        use crate::utils::egui_mpsc::SenderAsync;

        let temp_dir = tempfile::tempdir().expect("temp dir");
        let app_context = test_app_context(temp_dir.path());
        let (sender, _receiver) = tokio::sync::mpsc::channel::<TaskResult>(16);
        app_context
            .ensure_wallet_backend(SenderAsync::new(sender, app_context.egui_ctx().clone()))
            .await
            .expect("wallet backend");
        let backend = app_context.wallet_backend().expect("wired backend");
        (temp_dir, app_context, backend)
    }

    /// A test backend with one registered, unfunded wallet.
    async fn backend_with_registered_wallet() -> (
        tempfile::TempDir,
        std::sync::Arc<crate::context::AppContext>,
        std::sync::Arc<crate::wallet_backend::WalletBackend>,
        crate::model::wallet::WalletSeedHash,
        std::sync::Arc<platform_wallet::PlatformWallet>,
    ) {
        // Generated per run: no wallet secret is ever committed.
        backend_with_registered_seed(rand::random()).await
    }

    /// A test backend with the wallet of `seed` registered and unfunded.
    async fn backend_with_registered_seed(
        seed: [u8; 64],
    ) -> (
        tempfile::TempDir,
        std::sync::Arc<crate::context::AppContext>,
        std::sync::Arc<crate::wallet_backend::WalletBackend>,
        crate::model::wallet::WalletSeedHash,
        std::sync::Arc<platform_wallet::PlatformWallet>,
    ) {
        use crate::app::TaskResult;
        use crate::context::test_support::test_app_context;
        use crate::utils::egui_mpsc::SenderAsync;

        let temp_dir = tempfile::tempdir().expect("temp dir");
        let app_context = test_app_context(temp_dir.path());
        let (sender, _receiver) = tokio::sync::mpsc::channel::<TaskResult>(16);
        app_context
            .ensure_wallet_backend(SenderAsync::new(sender, app_context.egui_ctx().clone()))
            .await
            .expect("wallet backend");
        let backend = app_context.wallet_backend().expect("wired backend");
        let wallet = crate::model::wallet::Wallet::new_from_seed(
            seed,
            Network::Testnet,
            Some("Funding pool test".to_string()),
            None,
        )
        .expect("DET wallet");
        let seed_hash = wallet.seed_hash();
        backend
            .register_wallet_from_seed(&seed_hash, &seed, None)
            .await
            .expect("register wallet");
        let platform_wallet = backend
            .resolve_wallet(&seed_hash)
            .await
            .expect("platform wallet");
        (temp_dir, app_context, backend, seed_hash, platform_wallet)
    }

    /// Accounts named by several funding sources are pooled once, at the
    /// position of their first source, so the funding order is kept.
    #[test]
    fn pooled_account_types_keep_their_first_position_once() {
        use dash_sdk::dpp::key_wallet::account::{AccountType, StandardAccountType};

        let bip44 = AccountType::Standard {
            index: ChildIndex::ZERO,
            standard_account_type: StandardAccountType::BIP44Account,
        };
        let bip32 = AccountType::Standard {
            index: ChildIndex::ZERO,
            standard_account_type: StandardAccountType::BIP32Account,
        };
        let coinjoin = AccountType::CoinJoin {
            index: ChildIndex::ZERO,
        };

        assert_eq!(
            super::first_occurrences([bip32, bip44, bip32, coinjoin, bip44, bip32]),
            vec![bip32, bip44, coinjoin]
        );
        assert!(super::first_occurrences([]).is_empty());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn exact_asset_lock_fee_stops_waiting_for_a_busy_wallet() {
        let (_dir, _ctx, backend, seed_hash, wallet) = backend_with_registered_wallet().await;
        let read_guard = wallet.wallet_manager().read().await;
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(8),
            backend.asset_lock_fee_duffs(&seed_hash, 100_000),
        )
        .await
        .expect("the fee request must finish before the form's timeout");
        assert!(matches!(result, Err(TaskError::AssetLockFeeQuoteTimedOut)));
        drop(read_guard);
        assert!(
            wallet.wallet_manager().try_write().is_ok(),
            "a refused fee request must leave no queued build"
        );
    }

    /// Give `account_type` one confirmed UTXO per value, at height 200.
    pub(super) async fn fund_account(
        platform_wallet: &platform_wallet::PlatformWallet,
        account_type: dash_sdk::dpp::key_wallet::account::AccountType,
        txid_byte: u8,
        values: &[u64],
    ) {
        let wallet_id = platform_wallet.wallet_id();
        let mut manager = platform_wallet.wallet_manager().write().await;
        let account = manager
            .get_wallet_and_info(&wallet_id)
            .and_then(|(key_wallet, _)| key_wallet.accounts.account_of_type(account_type))
            .expect("funding account keys")
            .clone();
        let info = manager
            .get_wallet_info_mut(&wallet_id)
            .expect("wallet info");
        info.core_wallet.update_last_processed_height(200);
        let managed_account = info
            .core_wallet
            .accounts
            .funds_account_mut(&account_type)
            .expect("managed funding account");
        let funding_address = managed_account
            .next_receive_address(Some(&account.account_xpub))
            .expect("funding address");
        for (index, value) in values.iter().enumerate() {
            let outpoint = OutPoint::new(Txid::from_byte_array([txid_byte; 32]), index as u32);
            let mut utxo = Utxo::new(
                outpoint,
                TxOut {
                    value: *value,
                    script_pubkey: funding_address.script_pubkey(),
                },
                funding_address.clone(),
                100,
                false,
            );
            utxo.is_confirmed = true;
            managed_account.utxos.insert(outpoint, utxo);
        }
    }

    /// Asset locks fund from every pooled account, so funds held only in the
    /// BIP-32 account still count toward Max.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn asset_lock_max_counts_funds_outside_the_bip44_account() {
        use dash_sdk::dpp::key_wallet::account::{AccountType, StandardAccountType};

        let (_dir, _ctx, backend, seed_hash, platform_wallet) =
            backend_with_registered_wallet().await;
        fund_account(
            &platform_wallet,
            AccountType::Standard {
                index: ChildIndex::ZERO,
                standard_account_type: StandardAccountType::BIP32Account,
            },
            0x62,
            &[1_000_000],
        )
        .await;

        let quote = backend
            .asset_lock_max_amount(&seed_hash)
            .await
            .expect("asset-lock maximum");

        assert_eq!(
            quote.amount_duffs,
            1_000_000 - crate::model::fee_estimation::estimate_asset_lock_core_fee_duffs(1),
            "the BIP-32 funds can pay the whole amount less the miner fee"
        );
        let (fee, observed_inputs) = backend
            .asset_lock_fee_duffs(&seed_hash, quote.amount_duffs)
            .await
            .expect("exact fee for the quoted maximum");
        assert_eq!(quote.amount_duffs + fee, 1_000_000);
        assert_eq!(observed_inputs, quote.observed_inputs);
        assert!(matches!(
            backend
                .asset_lock_fee_duffs(&seed_hash, quote.amount_duffs + 1)
                .await,
            Err(TaskError::InsufficientFunds { .. })
        ));
        assert_eq!(
            quote.observed_inputs.final_funds_duffs, 1_000_000,
            "the composition key must cover the pooled account too"
        );
    }

    /// Dash Core relays at most 100 asset-lock inputs, so Max must not offer an
    /// amount only a larger lock could fund.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn asset_lock_max_stays_within_the_asset_lock_input_cap() {
        use dash_sdk::dpp::key_wallet::account::{AccountType, StandardAccountType};
        const UTXO_DUFFS: u64 = 100_000;
        const CAP: u64 = 100;

        let (_dir, _ctx, backend, seed_hash, platform_wallet) =
            backend_with_registered_wallet().await;
        fund_account(
            &platform_wallet,
            AccountType::Standard {
                index: ChildIndex::ZERO,
                standard_account_type: StandardAccountType::BIP44Account,
            },
            0x64,
            &[UTXO_DUFFS; 150],
        )
        .await;

        let quote = backend
            .asset_lock_max_amount(&seed_hash)
            .await
            .expect("asset-lock maximum");

        assert_eq!(
            quote.amount_duffs,
            CAP * UTXO_DUFFS
                - crate::model::fee_estimation::estimate_asset_lock_core_fee_duffs(CAP as usize),
            "Max must spend exactly the allowed inputs and pay their miner fee"
        );
    }

    /// A wallet whose only coin is neither confirmed nor InstantSend locked.
    /// Its asset-lock Max is a known zero, not a failed balance check, and an
    /// exact amount that coin could fund is refused before any secret is
    /// opened, with the amount that is still waiting.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn funds_awaiting_confirmation_quote_zero_and_are_refused_before_the_unlock() {
        use dash_sdk::dpp::key_wallet::account::{AccountType, StandardAccountType};
        const PENDING_DUFFS: u64 = 1_000_000;
        let account_type = AccountType::Standard {
            index: ChildIndex::ZERO,
            standard_account_type: StandardAccountType::BIP44Account,
        };

        let (_dir, _ctx, backend, seed_hash, platform_wallet) =
            backend_with_registered_wallet().await;
        fund_account(&platform_wallet, account_type, 0x67, &[PENDING_DUFFS]).await;
        {
            let wallet_id = platform_wallet.wallet_id();
            let mut manager = platform_wallet.wallet_manager().write().await;
            let info = manager
                .get_wallet_info_mut(&wallet_id)
                .expect("wallet info");
            let managed_account = info
                .core_wallet
                .accounts
                .funds_account_mut(&account_type)
                .expect("managed funding account");
            for utxo in managed_account.utxos.values_mut() {
                utxo.is_confirmed = false;
            }
        }

        let quote = backend
            .asset_lock_max_amount(&seed_hash)
            .await
            .expect("a wallet with only pending funds has a known Max");
        assert_eq!(quote.amount_duffs, 0);
        assert!(!quote.is_partial);

        let funding = platform_wallet::wallet::asset_lock::AssetLockFunding::FromWalletBalance {
            amount_duffs: PENDING_DUFFS / 2,
            account_index: 0,
            max_fee_duffs: None,
        };
        let refused = backend
            .ensure_asset_lock_within_input_cap(&seed_hash, &funding)
            .await;
        assert!(
            matches!(
                refused,
                Err(TaskError::AssetLockFundsAwaitingConfirmation {
                    waiting: PENDING_DUFFS,
                    source: None,
                })
            ),
            "{refused:?}"
        );
    }

    /// An exact amount only a lock above the cap could fund is refused before
    /// any secret is opened or anything is built.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_asset_lock_above_the_input_cap_is_refused_before_building() {
        use dash_sdk::dpp::key_wallet::account::{AccountType, StandardAccountType};
        const UTXO_DUFFS: u64 = 100_000;

        let (_dir, _ctx, backend, seed_hash, platform_wallet) =
            backend_with_registered_wallet().await;
        fund_account(
            &platform_wallet,
            AccountType::Standard {
                index: ChildIndex::ZERO,
                standard_account_type: StandardAccountType::BIP44Account,
            },
            0x66,
            &[UTXO_DUFFS; 150],
        )
        .await;

        let within = platform_wallet::wallet::asset_lock::AssetLockFunding::FromWalletBalance {
            amount_duffs: 50 * UTXO_DUFFS,
            account_index: 0,
            max_fee_duffs: None,
        };
        backend
            .ensure_asset_lock_within_input_cap(&seed_hash, &within)
            .await
            .expect("an amount within the cap passes");

        let result = backend
            .create_asset_lock_proof(
                &seed_hash,
                120 * UTXO_DUFFS,
                platform_wallet::AssetLockFundingType::AssetLockAddressTopUp,
                0,
            )
            .await;
        assert!(
            matches!(
                result,
                Err(TaskError::AssetLockTooManyInputs { count, max: 100 }) if count > 100
            ),
            "{result:?}"
        );
    }

    /// Every operation that can take or release Core input reservations
    /// moves both Max quote keys — the Core send key and the asset-lock input
    /// composition — so a quote made before it is never offered after it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_reserving_operation_invalidates_both_max_quotes() {
        use dash_sdk::dpp::key_wallet::account::{AccountType, StandardAccountType};

        let (_dir, _ctx, backend, seed_hash, platform_wallet) =
            backend_with_registered_wallet().await;
        fund_account(
            &platform_wallet,
            AccountType::Standard {
                index: ChildIndex::ZERO,
                standard_account_type: StandardAccountType::BIP44Account,
            },
            0x71,
            &[1_000_000],
        )
        .await;
        let keys = |backend: &crate::wallet_backend::WalletBackend| {
            (
                backend.core_send_quote_revision(&seed_hash),
                backend.asset_lock_probe_snapshot(&seed_hash).1,
            )
        };
        let before = keys(&backend);

        // Both refuse a shortfall before any prompt; each still ran as a
        // reserving operation.
        let send = backend
            .send_payment(&seed_hash, vec![(payment_recipient(), 50_000_000)])
            .await;
        assert!(send.is_err(), "{send:?}");
        let after_send = keys(&backend);
        assert_ne!(after_send.0, before.0, "a send moves the Core Max key");
        assert_ne!(after_send.1, before.1, "a send moves the asset-lock key");

        let lock = backend
            .create_asset_lock_proof(
                &seed_hash,
                50_000_000,
                platform_wallet::AssetLockFundingType::AssetLockAddressTopUp,
                0,
            )
            .await;
        assert!(lock.is_err(), "{lock:?}");
        let after_lock = keys(&backend);
        assert_ne!(
            after_lock.0, after_send.0,
            "an asset lock moves the Core Max key"
        );
        assert_ne!(
            after_lock.1, after_send.1,
            "an asset lock moves the asset-lock key"
        );
    }

    /// A shield from Platform above what the planner can shield is refused
    /// before the wallet is unlocked, with the planner's own verdict — here,
    /// a wallet with no Platform balance can shield nothing.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_shield_above_the_planner_maximum_is_refused_before_unlocking() {
        let (_dir, _ctx, backend, seed_hash, _platform_wallet) =
            backend_with_registered_wallet().await;
        let det_wallet = crate::model::wallet::Wallet::new_from_seed(
            rand::random(),
            Network::Testnet,
            None,
            None,
        )
        .expect("DET wallet");
        let path_index =
            crate::wallet_backend::PlatformPathIndex::from_wallet(&det_wallet, Network::Testnet);
        let before = backend.platform_shield_quote_revision(&seed_hash);

        let refused = backend
            .shield_from_balance(
                &seed_hash,
                &path_index,
                0,
                crate::wallet_backend::SHIELD_FROM_BALANCE_PAYMENT_ACCOUNT,
                100_000_000_000,
            )
            .await;

        assert!(
            matches!(
                refused,
                Err(TaskError::ShieldFromPlatformNothingShieldable { .. })
            ),
            "{refused:?}"
        );
        // The refused shield still ran as a shield: it moved the shield Max
        // key and, once settled, leaves the wallet free to quote again.
        assert_ne!(backend.platform_shield_quote_revision(&seed_hash), before);
        let quote = backend
            .spend_limit_credits(
                &seed_hash,
                crate::model::spend_limit::SpendLimitKind::ShieldFromPlatform,
            )
            .await;
        assert!(
            !matches!(quote, Err(TaskError::SpendInProgress)),
            "{quote:?}"
        );
    }

    /// A shield from Platform spends credits the balances its Max is keyed
    /// on keep showing until a sync pass reads them back, so while one is in
    /// flight no shield Max is quoted. Its key moves when the shield opens and
    /// again when it settles, and Core quotes are untouched.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn no_shield_max_is_quoted_while_a_shield_from_platform_is_in_flight() {
        let (_dir, _ctx, backend, seed_hash, _platform_wallet) =
            backend_with_registered_wallet().await;
        let kind = crate::model::spend_limit::SpendLimitKind::ShieldFromPlatform;
        let idle_key = backend.platform_shield_quote_revision(&seed_hash);
        let core_key = backend.core_send_quote_revision(&seed_hash);
        let idle = backend.spend_limit_credits(&seed_hash, kind).await;
        assert!(!matches!(idle, Err(TaskError::SpendInProgress)), "{idle:?}");

        let shielding = backend.begin_platform_shield(&seed_hash);
        let busy = backend.spend_limit_credits(&seed_hash, kind).await;
        assert!(matches!(busy, Err(TaskError::SpendInProgress)), "{busy:?}");
        let in_flight_key = backend.platform_shield_quote_revision(&seed_hash);
        assert_ne!(in_flight_key, idle_key, "opening a shield moves the key");
        assert_eq!(
            backend.core_send_quote_revision(&seed_hash),
            core_key,
            "a shield from Platform reserves no Core input"
        );
        drop(shielding);

        assert_ne!(
            backend.platform_shield_quote_revision(&seed_hash),
            in_flight_key,
            "settling a shield moves the key"
        );
        let settled = backend.spend_limit_credits(&seed_hash, kind).await;
        assert!(
            !matches!(settled, Err(TaskError::SpendInProgress)),
            "{settled:?}"
        );
    }

    /// After a spend from Platform addresses a sync pass runs, so the shield
    /// planner and DET's per-address balances stop showing the spent credits
    /// and the next shield Max is quoted from the new balances.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_spend_from_platform_addresses_runs_an_address_sync_pass() {
        let (_dir, _ctx, backend, _seed_hash, _platform_wallet) =
            backend_with_registered_wallet().await;
        let coordinator = backend.inner.pwm.platform_address_sync_arc();
        assert_eq!(coordinator.last_sync_unix_seconds(), None, "precondition");

        backend
            .sync_platform_addresses_after_spend(std::time::Duration::from_secs(60))
            .await;

        assert!(
            coordinator.last_sync_unix_seconds().is_some(),
            "no Platform-address sync pass ran after the spend"
        );
    }

    /// The Core send Max quoted for a wallet whose funds sit only in
    /// `account_type`, as the error it is refused with.
    async fn core_send_max_refusal(
        account_type: dash_sdk::dpp::key_wallet::account::AccountType,
        values: &[u64],
    ) -> Result<u64, TaskError> {
        let (_dir, _ctx, backend, seed_hash, platform_wallet) =
            backend_with_registered_wallet().await;
        fund_account(&platform_wallet, account_type, 0x73, values).await;
        backend
            .spend_limit_credits(
                &seed_hash,
                crate::model::spend_limit::SpendLimitKind::CoreSend {
                    destination: Default::default(),
                },
            )
            .await
    }

    /// Funds held only in CoinJoin are not "too low for the fee": the form
    /// must say they cannot be sent from here.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn core_send_max_names_coinjoin_only_funds_as_nothing_spendable() {
        use crate::model::spend_limit::CoreSendShortfall;
        use dash_sdk::dpp::key_wallet::account::AccountType;
        let coinjoin = AccountType::CoinJoin {
            index: ChildIndex::ZERO,
        };
        let (_dir, _ctx, backend, seed_hash, platform_wallet) =
            backend_with_registered_wallet().await;
        {
            // CoinJoin accounts have no receive chain; the coin's address
            // does not decide where a send may spend it from.
            let wallet_id = platform_wallet.wallet_id();
            let mut manager = platform_wallet.wallet_manager().write().await;
            let info = manager
                .get_wallet_info_mut(&wallet_id)
                .expect("wallet info");
            info.core_wallet.update_last_processed_height(200);
            let managed = info
                .core_wallet
                .accounts
                .funds_account_mut(&coinjoin)
                .expect("CoinJoin account");
            let outpoint = OutPoint::new(Txid::from_byte_array([0x77; 32]), 0);
            let mut utxo = Utxo::new(
                outpoint,
                TxOut {
                    value: 5_000_000,
                    script_pubkey: payment_recipient().script_pubkey(),
                },
                payment_recipient(),
                100,
                false,
            );
            utxo.is_confirmed = true;
            managed.utxos.insert(outpoint, utxo);
        }
        let quote = backend
            .spend_limit_credits(
                &seed_hash,
                crate::model::spend_limit::SpendLimitKind::CoreSend {
                    destination: Default::default(),
                },
            )
            .await;
        assert!(
            matches!(
                quote,
                Err(TaskError::CoreSendMaxUnavailable {
                    reason: CoreSendShortfall::NothingSpendable
                })
            ),
            "{quote:?}"
        );
    }

    /// Coins too small to pay for their own input leave a fee shortfall.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn core_send_max_names_dust_only_funds_as_below_the_fee() {
        use crate::model::spend_limit::CoreSendShortfall;
        use dash_sdk::dpp::key_wallet::account::{AccountType, StandardAccountType};
        let bip44 = AccountType::Standard {
            index: ChildIndex::ZERO,
            standard_account_type: StandardAccountType::BIP44Account,
        };
        let quote = core_send_max_refusal(bip44, &[100, 120]).await;
        assert!(
            matches!(
                quote,
                Err(TaskError::CoreSendMaxUnavailable {
                    reason: CoreSendShortfall::BelowFee
                })
            ),
            "{quote:?}"
        );
    }

    /// When every spendable coin is held by a build the wallet has not
    /// finished, the form says so instead of blaming the fee.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn core_send_max_names_reserved_funds_as_held() {
        use crate::model::spend_limit::{CoreSendShortfall, SpendLimitKind};
        use dash_sdk::dpp::key_wallet::account::{AccountType, StandardAccountType};
        let bip44 = AccountType::Standard {
            index: ChildIndex::ZERO,
            standard_account_type: StandardAccountType::BIP44Account,
        };
        let (_dir, _ctx, backend, seed_hash, platform_wallet) =
            backend_with_registered_wallet().await;
        fund_account(&platform_wallet, bip44, 0x74, &[2_000_000]).await;
        {
            let wallet_id = platform_wallet.wallet_id();
            let mut manager = platform_wallet.wallet_manager().write().await;
            let account = manager
                .get_wallet_and_info(&wallet_id)
                .and_then(|(key_wallet, _)| key_wallet.accounts.account_of_type(bip44))
                .expect("funding account keys")
                .clone();
            let managed = manager
                .get_wallet_info_mut(&wallet_id)
                .and_then(|info| info.core_wallet.accounts.funds_account_mut(&bip44))
                .expect("managed funding account");
            let (_, _, reservation) = TransactionBuilder::new()
                .set_current_height(200)
                .set_selection_strategy(SelectionStrategy::LargestFirst)
                .add_output(&payment_recipient(), 1_000_000)
                .add_funding(managed, &account)
                .build_unsigned_reserved()
                .expect("in-flight build");
            assert!(reservation.is_some(), "the in-flight build holds the coin");
        }

        let quote = backend
            .spend_limit_credits(
                &seed_hash,
                SpendLimitKind::CoreSend {
                    destination: Default::default(),
                },
            )
            .await;
        assert!(
            matches!(
                quote,
                Err(TaskError::CoreSendMaxUnavailable {
                    reason: CoreSendShortfall::HeldByPendingTransaction
                })
            ),
            "{quote:?}"
        );
    }

    /// A search that ran out of time before proving any amount is not a
    /// zero Max; one that proved an amount keeps it.
    #[test]
    fn a_timed_out_core_send_search_with_nothing_proven_is_not_a_zero_max() {
        assert!(matches!(
            super::core_send_search_outcome(0, true),
            Err(TaskError::SpendLimitTimedOut)
        ));
        assert!(matches!(
            super::core_send_search_outcome(5_000, true),
            Ok(5_000)
        ));
    }

    /// Wallet events that leave the coins a send can spend unchanged (a new
    /// block, a chainlock) must not re-key the Core Max quote; a new coin
    /// must.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn core_send_quote_revision_follows_the_coins_not_the_events() {
        use dash_sdk::dpp::key_wallet::account::{AccountType, StandardAccountType};
        let bip44 = AccountType::Standard {
            index: ChildIndex::ZERO,
            standard_account_type: StandardAccountType::BIP44Account,
        };
        let (_dir, _ctx, backend, seed_hash, platform_wallet) =
            backend_with_registered_wallet().await;
        let wallet_id = platform_wallet.wallet_id();
        fund_account(&platform_wallet, bip44, 0x75, &[1_000_000]).await;
        backend.inner.snapshots.recompute(&wallet_id);
        let funded = backend.core_send_quote_revision(&seed_hash);

        backend.inner.snapshots.recompute(&wallet_id);
        assert_eq!(
            backend.core_send_quote_revision(&seed_hash),
            funded,
            "a republish of the same coins keeps the quote"
        );

        fund_account(&platform_wallet, bip44, 0x76, &[2_000_000]).await;
        backend.inner.snapshots.recompute(&wallet_id);
        assert_ne!(
            backend.core_send_quote_revision(&seed_hash),
            funded,
            "a new coin re-keys the quote"
        );
    }

    /// While an operation that can reserve Core inputs is in flight, its
    /// reservation lands at an instant no quote can see, so neither Max is
    /// quoted: both report the operation instead of a number, without a dry
    /// run. Once it ends, both quote again under a new key.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn no_max_is_quoted_while_a_reserving_operation_is_in_flight() {
        use dash_sdk::dpp::key_wallet::account::{AccountType, StandardAccountType};

        let (_dir, _ctx, backend, seed_hash, platform_wallet) =
            backend_with_registered_wallet().await;
        fund_account(
            &platform_wallet,
            AccountType::Standard {
                index: ChildIndex::ZERO,
                standard_account_type: StandardAccountType::BIP44Account,
            },
            0x72,
            &[1_000_000],
        )
        .await;
        let core_kind = crate::model::spend_limit::SpendLimitKind::CoreSend {
            destination: Default::default(),
        };

        let spend = backend.begin_core_spend(&seed_hash);
        let core = backend.spend_limit_credits(&seed_hash, core_kind).await;
        assert!(matches!(core, Err(TaskError::SpendInProgress)), "{core:?}");
        let lock = backend.asset_lock_max_amount(&seed_hash).await;
        assert!(
            matches!(lock, Err(TaskError::SpendInProgress)),
            "{:?}",
            lock.map(|quote| quote.amount_duffs)
        );
        let in_flight_key = backend.core_send_quote_revision(&seed_hash);
        drop(spend);

        assert_ne!(backend.core_send_quote_revision(&seed_hash), in_flight_key);
        let core = backend
            .spend_limit_credits(&seed_hash, core_kind)
            .await
            .expect("Core Max after the operation");
        assert!(core > 0, "{core}");
        let lock = backend
            .asset_lock_max_amount(&seed_hash)
            .await
            .expect("asset-lock Max after the operation");
        assert!(lock.amount_duffs > 0, "{}", lock.amount_duffs);
    }

    /// Busy withholds only the Max quotes: an explicit amount started while
    /// another reserving operation is open still gets the reservation-aware
    /// dry run, not `SpendInProgress`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_explicit_amount_is_checked_while_a_reserving_operation_is_in_flight() {
        use dash_sdk::dpp::key_wallet::account::{AccountType, StandardAccountType};

        let (_dir, _ctx, backend, seed_hash, platform_wallet) =
            backend_with_registered_wallet().await;
        fund_account(
            &platform_wallet,
            AccountType::Standard {
                index: ChildIndex::ZERO,
                standard_account_type: StandardAccountType::BIP44Account,
            },
            0x74,
            &[1_000_000],
        )
        .await;
        let _other_operation = backend.begin_core_spend(&seed_hash);

        backend
            .ensure_asset_lock_amount_within_input_cap(&seed_hash, 500_000)
            .await
            .expect("an affordable explicit asset lock passes");
        backend
            .ensure_core_payment_builds(&seed_hash, &[(payment_recipient(), 500_000)])
            .await
            .expect("an affordable explicit payment passes");
        let short = backend
            .ensure_asset_lock_amount_within_input_cap(&seed_hash, 5_000_000)
            .await;
        assert!(
            matches!(short, Err(TaskError::InsufficientFunds { .. })),
            "{short:?}"
        );
    }

    /// A P2SH output is two bytes smaller than a P2PKH one, so the payment
    /// to a P2SH address can be larger by that much fee. Its Max is quoted
    /// for that script and is exactly the largest amount the build accepts.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn core_send_max_is_quoted_for_the_destination_script() {
        use crate::model::spend_limit::{CoreDestinationScript, SpendLimitKind};
        use dash_sdk::dpp::key_wallet::account::{AccountType, StandardAccountType};

        let (_dir, _ctx, backend, seed_hash, platform_wallet) =
            backend_with_registered_wallet().await;
        fund_account(
            &platform_wallet,
            AccountType::Standard {
                index: ChildIndex::ZERO,
                standard_account_type: StandardAccountType::BIP44Account,
            },
            0x73,
            &[1_000_000],
        )
        .await;
        let quote = |destination| {
            let backend = backend.clone();
            async move {
                backend
                    .spend_limit_credits(&seed_hash, SpendLimitKind::CoreSend { destination })
                    .await
                    .expect("Core send maximum")
                    / dash_sdk::dpp::balances::credits::CREDITS_PER_DUFF
            }
        };
        let p2pkh_max = quote(CoreDestinationScript::PubkeyHash).await;
        let p2sh_max = quote(CoreDestinationScript::ScriptHash).await;
        assert!(p2sh_max > p2pkh_max, "{p2sh_max} <= {p2pkh_max}");

        let p2sh = Address::new(
            Network::Testnet,
            dash_sdk::dpp::dashcore::address::Payload::ScriptHash(
                dash_sdk::dpp::dashcore::ScriptHash::from_byte_array(rand::random()),
            ),
        );
        backend
            .ensure_core_payment_builds(&seed_hash, &[(p2sh.clone(), p2sh_max)])
            .await
            .expect("the P2SH Max must build");
        let over = backend
            .ensure_core_payment_builds(&seed_hash, &[(p2sh, p2sh_max + 1)])
            .await;
        assert!(
            matches!(over, Err(TaskError::InsufficientFunds { .. })),
            "one duff above the P2SH Max must be a shortfall: {over:?}"
        );
    }

    /// An exact asset lock the wallet cannot fund is refused by the guard,
    /// before any secret is opened, with the balance advice a shortfall
    /// deserves — not left to fail inside the build after the unlock.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_unaffordable_asset_lock_is_refused_before_unlocking() {
        use dash_sdk::dpp::key_wallet::account::{AccountType, StandardAccountType};
        const FUNDED_DUFFS: u64 = 1_000_000;
        const AMOUNT_DUFFS: u64 = 5_000_000;

        let (_dir, _ctx, backend, seed_hash, platform_wallet) =
            backend_with_registered_wallet().await;
        fund_account(
            &platform_wallet,
            AccountType::Standard {
                index: ChildIndex::ZERO,
                standard_account_type: StandardAccountType::BIP44Account,
            },
            0x70,
            &[FUNDED_DUFFS],
        )
        .await;

        let refused = backend
            .ensure_asset_lock_amount_within_input_cap(&seed_hash, AMOUNT_DUFFS)
            .await;

        assert!(
            matches!(
                refused,
                Err(TaskError::InsufficientFunds { available, required })
                    if available <= FUNDED_DUFFS && required >= AMOUNT_DUFFS
            ),
            "{refused:?}"
        );
    }

    /// A password prompt that, while the "user" types, spends one UTXO from
    /// the wallet — the wallet changing between the pre-check and the build.
    struct SpendWhilePrompting {
        wallet: std::sync::OnceLock<std::sync::Arc<platform_wallet::PlatformWallet>>,
        account_type: dash_sdk::dpp::key_wallet::account::AccountType,
        spent: OutPoint,
        password: String,
        asks: std::sync::atomic::AtomicUsize,
    }

    #[async_trait::async_trait]
    impl crate::wallet_backend::secret_prompt::SecretPrompt for SpendWhilePrompting {
        async fn request(
            &self,
            _request: crate::wallet_backend::secret_prompt::SecretPromptRequest,
        ) -> Result<
            crate::wallet_backend::secret_prompt::SecretPromptReply,
            crate::wallet_backend::secret_prompt::SecretPromptCancelled,
        > {
            self.asks.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let wallet = self.wallet.get().expect("wallet wired before the prompt");
            let wallet_id = wallet.wallet_id();
            let mut manager = wallet.wallet_manager().write().await;
            let removed = manager
                .get_wallet_info_mut(&wallet_id)
                .and_then(|info| {
                    info.core_wallet
                        .accounts
                        .funds_account_mut(&self.account_type)
                })
                .and_then(|account| account.utxos.remove(&self.spent));
            assert!(removed.is_some(), "the prompt must spend the large UTXO");
            Ok(
                crate::wallet_backend::secret_prompt::SecretPromptReply::new(
                    platform_wallet_storage::secrets::SecretString::new(self.password.clone()),
                    crate::wallet_backend::secret_prompt::RememberPolicy::None,
                ),
            )
        }

        fn is_interactive(&self) -> bool {
            true
        }
    }

    /// The cap pre-check runs before the password prompt so a doomed lock
    /// never asks for it. The wallet can change while the user types, so
    /// the cap is checked again right before the build: an amount that now
    /// needs more inputs than an asset lock may carry is refused, never
    /// built and broadcast.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_asset_lock_pushed_over_the_input_cap_while_prompting_is_refused() {
        use crate::app::TaskResult;
        use crate::context::test_support::test_app_context;
        use crate::utils::egui_mpsc::SenderAsync;
        use dash_sdk::dpp::key_wallet::account::{AccountType, StandardAccountType};
        const SMALL_DUFFS: u64 = 100_000;
        const LARGE_DUFFS: u64 = 10_000_000;
        // With the large UTXO about 22 inputs; without it about 121.
        const AMOUNT_DUFFS: u64 = 12_000_000;
        let bip44 = AccountType::Standard {
            index: ChildIndex::ZERO,
            standard_account_type: StandardAccountType::BIP44Account,
        };

        // Generated per run: no wallet secret is ever committed.
        let password = hex::encode(rand::random::<[u8; 16]>());
        let seed: [u8; 64] = rand::random();
        let temp_dir = tempfile::tempdir().expect("temp dir");
        let app_context = test_app_context(temp_dir.path());
        let prompt = std::sync::Arc::new(SpendWhilePrompting {
            wallet: std::sync::OnceLock::new(),
            account_type: bip44,
            spent: OutPoint::new(Txid::from_byte_array([0x68; 32]), 0),
            password: password.clone(),
            asks: std::sync::atomic::AtomicUsize::new(0),
        });
        app_context.install_secret_prompt(prompt.clone());
        let (sender, _receiver) = tokio::sync::mpsc::channel::<TaskResult>(16);
        app_context
            .ensure_wallet_backend(SenderAsync::new(sender, app_context.egui_ctx().clone()))
            .await
            .expect("wallet backend");
        let backend = app_context.wallet_backend().expect("wired backend");
        let seed_hash = crate::model::wallet::Wallet::new_from_seed(
            seed,
            Network::Testnet,
            Some("Cap race test".to_string()),
            None,
        )
        .expect("DET wallet")
        .seed_hash();
        backend
            .register_wallet_from_seed(&seed_hash, &seed, None)
            .await
            .expect("register wallet");
        crate::wallet_backend::wallet_seed_store::WalletSeedView::new(&app_context.secret_store())
            .set_protected(
                &seed_hash,
                &seed,
                &platform_wallet_storage::secrets::SecretString::new(password),
            )
            .expect("protected seed");
        let platform_wallet = backend
            .resolve_wallet(&seed_hash)
            .await
            .expect("platform wallet");
        prompt
            .wallet
            .set(std::sync::Arc::clone(&platform_wallet))
            .unwrap_or_else(|_| panic!("wallet set once"));
        fund_account(&platform_wallet, bip44, 0x68, &[LARGE_DUFFS]).await;
        fund_account(&platform_wallet, bip44, 0x69, &[SMALL_DUFFS; 150]).await;
        backend
            .ensure_asset_lock_amount_within_input_cap(&seed_hash, AMOUNT_DUFFS)
            .await
            .expect("precondition: the amount fits the cap before the prompt");

        let result = tokio::time::timeout(
            std::time::Duration::from_secs(60),
            backend.create_asset_lock_proof(
                &seed_hash,
                AMOUNT_DUFFS,
                platform_wallet::AssetLockFundingType::AssetLockAddressTopUp,
                0,
            ),
        )
        .await
        .expect("the refusal must not wait on the network");

        assert_eq!(
            prompt.asks.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "the pre-check passed, so the password was asked once"
        );
        assert!(
            matches!(
                result,
                Err(TaskError::AssetLockTooManyInputs { count, max: 100 }) if count > 100
            ),
            "{result:?}"
        );
    }

    fn payment_recipient() -> Address {
        Address::p2pkh(
            &PublicKey::from_slice(&[0x02; 33]).expect("valid compressed public key"),
            Network::Testnet,
        )
    }

    /// Core sends pool BIP-44, BIP-32 and DashPay receiving funds, so Max
    /// covers all of them and is exactly the largest amount the pooled
    /// payment build accepts: one duff more is refused as a shortfall.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn core_send_max_is_the_largest_amount_the_pooled_build_accepts() {
        use crate::model::spend_limit::SpendLimitKind;
        use dash_sdk::dpp::balances::credits::CREDITS_PER_DUFF;
        use dash_sdk::dpp::key_wallet::account::{AccountType, StandardAccountType};

        let (_dir, _ctx, backend, seed_hash, platform_wallet) =
            backend_with_registered_wallet().await;
        fund_account(
            &platform_wallet,
            AccountType::Standard {
                index: ChildIndex::ZERO,
                standard_account_type: StandardAccountType::BIP44Account,
            },
            0x68,
            &[700_000, 1_234_567],
        )
        .await;
        fund_account(
            &platform_wallet,
            AccountType::Standard {
                index: ChildIndex::ZERO,
                standard_account_type: StandardAccountType::BIP32Account,
            },
            0x69,
            // The 100-duff output costs more to spend than it brings.
            &[500_000, 100],
        )
        .await;

        let max_credits = backend
            .spend_limit_credits(
                &seed_hash,
                SpendLimitKind::CoreSend {
                    destination: Default::default(),
                },
            )
            .await
            .expect("Core send maximum");
        assert_eq!(max_credits % CREDITS_PER_DUFF, 0);
        let max_duffs = max_credits / CREDITS_PER_DUFF;
        assert!(
            max_duffs > 2_400_000 && max_duffs < 2_434_567,
            "Max must cover the BIP-44 and BIP-32 funds, less the fee: {max_duffs}"
        );

        backend
            .ensure_core_payment_builds(&seed_hash, &[(payment_recipient(), max_duffs)])
            .await
            .expect("the quoted Max must build");
        let over = backend
            .ensure_core_payment_builds(&seed_hash, &[(payment_recipient(), max_duffs + 1)])
            .await;
        assert!(
            matches!(over, Err(TaskError::InsufficientFunds { .. })),
            "one duff above Max must be a shortfall: {over:?}"
        );
    }

    /// Inputs reserved by another in-flight build cannot fund this send, so
    /// Max is what the reservation-aware pooled build accepts now — not
    /// upstream's quote, which counts reserved inputs.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn core_send_max_leaves_out_inputs_reserved_by_another_build() {
        use crate::model::spend_limit::SpendLimitKind;
        use dash_sdk::dpp::key_wallet::account::{AccountType, StandardAccountType};
        const RESERVED_DUFFS: u64 = 1_234_567;
        const FREE_DUFFS: u64 = 700_000;
        let bip44 = AccountType::Standard {
            index: ChildIndex::ZERO,
            standard_account_type: StandardAccountType::BIP44Account,
        };

        let (_dir, _ctx, backend, seed_hash, platform_wallet) =
            backend_with_registered_wallet().await;
        fund_account(&platform_wallet, bip44, 0x6f, &[FREE_DUFFS, RESERVED_DUFFS]).await;
        // Another build takes the large input and has not broadcast yet.
        {
            let wallet_id = platform_wallet.wallet_id();
            let mut manager = platform_wallet.wallet_manager().write().await;
            let account = manager
                .get_wallet_and_info(&wallet_id)
                .and_then(|(key_wallet, _)| key_wallet.accounts.account_of_type(bip44))
                .expect("funding account keys")
                .clone();
            let managed = manager
                .get_wallet_info_mut(&wallet_id)
                .and_then(|info| info.core_wallet.accounts.funds_account_mut(&bip44))
                .expect("managed funding account");
            let (_, _, reservation) = TransactionBuilder::new()
                .set_current_height(200)
                .set_selection_strategy(SelectionStrategy::LargestFirst)
                .add_output(&payment_recipient(), 1_000_000)
                .add_funding(managed, &account)
                .build_unsigned_reserved()
                .expect("in-flight build");
            assert!(reservation.is_some(), "the in-flight build holds its input");
        }

        let quote = backend
            .spend_limit(
                &seed_hash,
                SpendLimitKind::CoreSend {
                    destination: Default::default(),
                },
            )
            .await
            .expect("Core send maximum");
        let max_duffs = quote.max_credits / dash_sdk::dpp::balances::credits::CREDITS_PER_DUFF;

        assert!(
            max_duffs > 0 && max_duffs < FREE_DUFFS,
            "Max must come from the unreserved input only: {max_duffs}"
        );
        // The fee shown beside it is the free coin's, not that of both coins
        // the snapshot holds: Max and fee add up to the free coin exactly.
        let core_fee = quote.core_fee.expect("a Core quote carries its fee");
        assert_eq!(core_fee.spendable_input_count, 1);
        assert_eq!(core_fee.spendable_total_duffs, Some(FREE_DUFFS));
        let shown = crate::model::fee_estimation::estimate_core_payment_fee_duffs(
            CoreDestinationScript::PubkeyHash,
            max_duffs,
            Some((max_duffs, core_fee)),
            2,
        );
        assert_eq!(max_duffs + shown, FREE_DUFFS);
        backend
            .ensure_core_payment_builds(&seed_hash, &[(payment_recipient(), max_duffs)])
            .await
            .expect("the quoted Max must build around the reservation");
        let over = backend
            .ensure_core_payment_builds(&seed_hash, &[(payment_recipient(), max_duffs + 1)])
            .await;
        assert!(
            matches!(over, Err(TaskError::InsufficientFunds { .. })),
            "one duff above Max must be a shortfall: {over:?}"
        );
    }

    /// When the coins left after another build's reservation net less than
    /// the payment script's dust threshold, no Max is offered: a payment that
    /// small builds, but the network will not relay it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn core_send_max_is_not_offered_below_dust_after_a_reservation() {
        use crate::model::spend_limit::{CoreSendShortfall, SpendLimitKind};
        use dash_sdk::dpp::key_wallet::account::{AccountType, StandardAccountType};
        const RESERVED_DUFFS: u64 = 1_234_567;
        // Above its own input's fee, but nets below the P2PKH dust threshold.
        const FREE_DUFFS: u64 = 700;
        let bip44 = AccountType::Standard {
            index: ChildIndex::ZERO,
            standard_account_type: StandardAccountType::BIP44Account,
        };

        let (_dir, _ctx, backend, seed_hash, platform_wallet) =
            backend_with_registered_wallet().await;
        fund_account(&platform_wallet, bip44, 0x75, &[FREE_DUFFS, RESERVED_DUFFS]).await;
        {
            let wallet_id = platform_wallet.wallet_id();
            let mut manager = platform_wallet.wallet_manager().write().await;
            let account = manager
                .get_wallet_and_info(&wallet_id)
                .and_then(|(key_wallet, _)| key_wallet.accounts.account_of_type(bip44))
                .expect("funding account keys")
                .clone();
            let managed = manager
                .get_wallet_info_mut(&wallet_id)
                .and_then(|info| info.core_wallet.accounts.funds_account_mut(&bip44))
                .expect("managed funding account");
            let (_, _, reservation) = TransactionBuilder::new()
                .set_current_height(200)
                .set_selection_strategy(SelectionStrategy::LargestFirst)
                .add_output(&payment_recipient(), 1_000_000)
                .add_funding(managed, &account)
                .build_unsigned_reserved()
                .expect("in-flight build");
            assert!(
                reservation.is_some(),
                "the in-flight build holds the large coin"
            );
        }

        let quote = backend
            .spend_limit_credits(
                &seed_hash,
                SpendLimitKind::CoreSend {
                    destination: CoreDestinationScript::PubkeyHash,
                },
            )
            .await;
        assert!(
            matches!(
                quote,
                Err(TaskError::CoreSendMaxUnavailable {
                    reason: CoreSendShortfall::HeldByPendingTransaction
                })
            ),
            "{quote:?}"
        );
    }

    /// The quoted Max survives the real pooled finalize — signing included —
    /// and only the broadcast, with no network here, is what stops it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn core_send_max_is_signed_by_the_pooled_finalizer() {
        use crate::model::spend_limit::SpendLimitKind;
        use dash_sdk::dpp::balances::credits::CREDITS_PER_DUFF;
        use dash_sdk::dpp::key_wallet::account::{AccountType, StandardAccountType};

        let (_dir, ctx, backend) = backend_without_wallets().await;
        // Registered through the app, so the seed is in the vault and the
        // signer can open it without a prompt.
        // Generated per run: no wallet secret is ever committed.
        let seed: [u8; 64] = rand::random();
        let wallet = crate::model::wallet::Wallet::new_from_seed(
            seed,
            Network::Testnet,
            Some("Signing test".to_string()),
            None,
        )
        .expect("DET wallet");
        let (seed_hash, _) = ctx
            .register_wallet(
                wallet,
                &seed,
                crate::model::wallet::birth_height::WalletOrigin::Fresh,
            )
            .expect("register wallet");
        // Offline registration with the backend is slow; wait for it.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while !backend.is_wallet_registered(&seed_hash) {
            assert!(
                std::time::Instant::now() < deadline,
                "the wallet must register with the backend"
            );
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        let platform_wallet = backend
            .resolve_wallet(&seed_hash)
            .await
            .expect("platform wallet");
        fund_account(
            &platform_wallet,
            AccountType::Standard {
                index: ChildIndex::ZERO,
                standard_account_type: StandardAccountType::BIP32Account,
            },
            0x6d,
            &[1_000_000, 250_000],
        )
        .await;
        let max_duffs = backend
            .spend_limit_credits(
                &seed_hash,
                SpendLimitKind::CoreSend {
                    destination: Default::default(),
                },
            )
            .await
            .expect("Core send maximum")
            / CREDITS_PER_DUFF;

        let result = tokio::time::timeout(
            std::time::Duration::from_secs(60),
            backend.send_payment(&seed_hash, vec![(payment_recipient(), max_duffs)]),
        )
        .await
        .expect("an offline send settles");
        assert!(
            matches!(
                &result,
                Err(TaskError::WalletBackend { source })
                    if matches!(
                        source.as_ref(),
                        platform_wallet::error::PlatformWalletError::TransactionBroadcast(_)
                    )
            ),
            "the pooled finalize must build and sign Max; only the broadcast may fail: {result:?}"
        );
    }

    /// A payment no pooled build can fund is refused before any secret is
    /// opened, with balance advice rather than a generic failure.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_unfundable_payment_is_refused_before_signing() {
        use dash_sdk::dpp::key_wallet::account::{AccountType, StandardAccountType};

        let (_dir, _ctx, backend, seed_hash, platform_wallet) =
            backend_with_registered_wallet().await;
        fund_account(
            &platform_wallet,
            AccountType::Standard {
                index: ChildIndex::ZERO,
                standard_account_type: StandardAccountType::BIP32Account,
            },
            0x6b,
            &[1_000_000],
        )
        .await;

        let result = backend
            .send_payment(&seed_hash, vec![(payment_recipient(), 2_000_000)])
            .await;
        assert!(
            matches!(result, Err(TaskError::InsufficientFunds { .. })),
            "{result:?}"
        );
    }
}
