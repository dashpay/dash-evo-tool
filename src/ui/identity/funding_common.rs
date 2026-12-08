use crate::backend_task::error::TaskError;
use crate::model::address::AddressKind;
use crate::model::asset_lock::{
    AssetLockAmountError, asset_lock_user_amount_range, validate_asset_lock_amount,
    validate_asset_lock_minimum,
};
use crate::model::fee_estimation::{estimate_asset_lock_core_fee_duffs, format_duffs_as_dash};
use crate::model::spend_limit::CoreDestinationScript;
use crate::model::wallet::Wallet;
use crate::ui::components::amount_input::AmountInput;
use crate::ui::state::TrackedAssetLockCache;
use dash_sdk::dashcore_rpc::dashcore::Address;
use dash_sdk::dashcore_rpc::dashcore::Network;
use dash_sdk::dashcore_rpc::dashcore::transaction::special_transaction::TransactionPayload;
use dash_sdk::dpp::balances::credits::CREDITS_PER_DUFF;
use dash_sdk::dpp::dashcore::{OutPoint, TxOut};
use egui::Ui;
use platform_wallet::wallet::asset_lock::tracked::{AssetLockStatus, TrackedAssetLock};
use std::fmt;
use std::sync::{Arc, RwLock};

/// How the user chooses to fund an identity operation. Shared by the
/// create-identity and top-up screens (both render the same chooser), so the
/// enum, its labels, and the default pre-selection live in one place.
#[derive(Debug, PartialEq, Eq, Copy, Clone)]
pub enum FundingMethod {
    NoSelection,
    UseUnusedAssetLock,
    UseWalletBalance,
    /// Use Platform Address credits.
    UsePlatformAddress,
    /// Receive a fresh Dash deposit to a shown address/QR, then fund from it.
    ReceiveDeposit,
}

impl fmt::Display for FundingMethod {
    /// Everyday-user labels. `UseUnusedAssetLock` deliberately avoids "asset
    /// lock" jargon — in the create context it reads as recovering an
    /// interrupted setup. Top-Up uses [`FundingMethod::top_up_label`] instead.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let output = match self {
            FundingMethod::NoSelection => "Select how to fund",
            FundingMethod::UseWalletBalance => "From your wallet (recommended)",
            FundingMethod::UseUnusedAssetLock => "Recover an unfinished funding",
            FundingMethod::UsePlatformAddress => "Use a Platform address",
            FundingMethod::ReceiveDeposit => "Receive a new deposit",
        };
        write!(f, "{}", output)
    }
}

impl FundingMethod {
    /// Top-Up-context label. Shares [`Display`]'s wording except for
    /// `UseUnusedAssetLock`: an existing identity being topped up was never
    /// mid-setup, so "recover an unfinished funding" doesn't fit — it just
    /// reuses an existing funding transaction.
    /// The balance kind a wallet picker counts for this method: the funds
    /// the method draws on.
    pub fn balance_kind(&self) -> AddressKind {
        match self {
            FundingMethod::UsePlatformAddress => AddressKind::Platform,
            _ => AddressKind::Core,
        }
    }

    pub fn top_up_label(&self) -> &'static str {
        match self {
            FundingMethod::NoSelection => "Select how to fund",
            FundingMethod::UseWalletBalance => "From your wallet (recommended)",
            FundingMethod::UseUnusedAssetLock => "Use an existing funding transaction",
            FundingMethod::UsePlatformAddress => "Use a Platform address",
            FundingMethod::ReceiveDeposit => "Receive a new deposit",
        }
    }
}

/// The funding-method chooser's starting state for a wallet that either does
/// or doesn't have spendable balance (§B.9: pre-select `UseWalletBalance`
/// only when it is actually available; otherwise start unselected rather
/// than land on a method the ComboBox itself wouldn't offer). A pure function
/// so the decision is testable without constructing a real wallet/balance
/// snapshot.
pub fn default_funding_state(wallet_has_balance: bool) -> (FundingMethod, WalletFundedScreenStep) {
    if wallet_has_balance {
        (
            FundingMethod::UseWalletBalance,
            WalletFundedScreenStep::ReadyToCreate,
        )
    } else {
        (
            FundingMethod::NoSelection,
            WalletFundedScreenStep::ChooseFundingMethod,
        )
    }
}

/// Resolve the funding method and step after the selected wallet changes.
///
/// While the user has not made an explicit choice, the screen re-applies its
/// default pre-selection for the new wallet, so the chooser always tracks a
/// wallet the current selection can actually be funded from. Once a method has
/// been chosen explicitly, a wallet switch preserves it untouched — a switch
/// must never silently change a funding method the user picked on purpose.
pub fn funding_method_after_switch(
    user_chose_method: bool,
    current: (FundingMethod, WalletFundedScreenStep),
    new_wallet_has_balance: bool,
) -> (FundingMethod, WalletFundedScreenStep) {
    if user_chose_method {
        current
    } else {
        default_funding_state(new_wallet_has_balance)
    }
}

/// Whether a wallet holding `spendable_duffs` can cover `minimum_credits` of
/// platform fees. Shared by the Create-Identity and Top-Up wallet-balance
/// funding gates so the duffs -> credits conversion has one source of truth.
pub fn spendable_covers_minimum(spendable_duffs: u64, minimum_credits: u64) -> bool {
    spendable_duffs.saturating_mul(CREDITS_PER_DUFF) >= minimum_credits
}

/// Resolve a polling snapshot for the address shown by the deposit flow.
/// Advancement and prefill are both bounded by funds at that address, never by
/// unrelated spendable funds elsewhere in the wallet.
///
/// `form_offers_amount` is the form's own answer to whether it has an amount
/// to offer from the deposit. Once known it decides: the form opens when it
/// has one, and a form with nothing to offer returns to the deposit request.
/// While it is `None` the balance at the address stands in for it.
pub fn snapshot_deposit_outcome(
    current_step: WalletFundedScreenStep,
    address_balance_duffs: u64,
    minimum_credits: u64,
    form_offers_amount: Option<bool>,
) -> (WalletFundedScreenStep, Option<u64>) {
    let advance = current_step == WalletFundedScreenStep::WaitingOnFunds
        && form_offers_amount
            .unwrap_or_else(|| spendable_covers_minimum(address_balance_duffs, minimum_credits));
    let next_step = if advance {
        WalletFundedScreenStep::FundsReceived
    } else if current_step == WalletFundedScreenStep::FundsReceived
        && form_offers_amount == Some(false)
    {
        WalletFundedScreenStep::WaitingOnFunds
    } else {
        current_step
    };
    let prefill =
        advance.then(|| max_amount_after_fee_reserve(address_balance_duffs, minimum_credits));
    (next_step, prefill)
}

/// Whether the QR flow should dispatch a new receive-address request.
pub fn should_queue_funding_address(
    has_address: bool,
    request_pending: bool,
    request_in_flight: bool,
    request_failed: bool,
) -> bool {
    !has_address && !request_pending && !request_in_flight && !request_failed
}

/// Restore an amount-entry step after a failed funding task without moving a
/// deposit-address failure away from its retry view.
pub fn step_after_task_failure(current_step: WalletFundedScreenStep) -> WalletFundedScreenStep {
    match current_step {
        WalletFundedScreenStep::WaitingForAssetLock
        | WalletFundedScreenStep::WaitingForPlatformAcceptance => {
            WalletFundedScreenStep::ReadyToCreate
        }
        _ => current_step,
    }
}

/// The largest amount, in credits, a "Max" button can safely offer from a
/// wallet holding `spendable_duffs`, after reserving `fee_credits` for the
/// platform fee. Built on `spendable_duffs` (not the wallet's `total`, which
/// also counts immature/locked funds coin selection cannot touch) so the
/// offered amount never exceeds what the wallet can actually send.
pub fn max_amount_after_fee_reserve(spendable_duffs: u64, fee_credits: u64) -> u64 {
    spendable_duffs
        .saturating_mul(CREDITS_PER_DUFF)
        .saturating_sub(fee_credits)
}

/// Shown instead of an amount when nothing the wallet can send covers the fee.
pub const FUNDING_FEE_NOT_COVERED: &str = "The amount you can use is too small to cover the network fee. Add more Dash to your wallet and try again.";

/// What a wallet must hold, in credits, before any amount it can send covers
/// the network fee once `reserve_duffs` is kept back. Every "add at least" text
/// and deposit threshold reads this, so none of them asks for an amount the
/// form then cannot use.
pub fn required_wallet_credits(minimum_duffs: Option<u64>, reserve_duffs: u64) -> u64 {
    minimum_duffs
        .unwrap_or(0)
        .saturating_add(reserve_duffs)
        .saturating_mul(CREDITS_PER_DUFF)
}

/// A single incoming payment must fund the operation and its own Core fee.
/// After it arrives the wallet's live builder determines what can be spent.
pub fn required_deposit_credits(minimum_duffs: Option<u64>, reserve_duffs: u64) -> u64 {
    required_wallet_credits(minimum_duffs, reserve_duffs)
        .saturating_add(estimate_asset_lock_core_fee_duffs(1).saturating_mul(CREDITS_PER_DUFF))
}

/// Which payment the QR requests and why the deposit form is still waiting.
pub(super) enum DepositRequest {
    Initial {
        required_duffs: u64,
        received_duffs: u64,
    },
    AwaitingConfirmation(u64),
    Checking(u64),
    Additional(u64),
    SeparatePayment(u64),
}

impl DepositRequest {
    pub(super) fn for_wallet(
        ctx: &crate::context::AppContext,
        seed: Option<crate::model::wallet::WalletSeedHash>,
        address: &Address,
        quotes: &crate::ui::state::AssetLockBalanceCache,
        minimum_duffs: Option<u64>,
        reserve_duffs: u64,
        last_received_duffs: u64,
    ) -> Self {
        let single = required_deposit_credits(minimum_duffs, reserve_duffs) / CREDITS_PER_DUFF;
        let observation = seed.and_then(|seed| {
            ctx.asset_lock_deposit_snapshot(&seed, address)
                .map(|snapshot| (seed, snapshot))
        });
        let received = observation
            .as_ref()
            .map_or(last_received_duffs, |(_, snapshot)| snapshot.received_duffs);
        if received == 0 {
            return Self::Initial {
                required_duffs: single,
                received_duffs: 0,
            };
        }
        let target = required_wallet_credits(minimum_duffs, reserve_duffs) / CREDITS_PER_DUFF;
        if let Some((seed, snapshot)) = observation {
            if snapshot.has_unconfirmed && received >= single {
                return Self::AwaitingConfirmation(single);
            }
            if snapshot.final_duffs == received
                && !quotes.should_offer_retry(&seed)
                && let Some(max) = quotes.get_current(&seed, &snapshot.inputs)
            {
                let wallet_shortfall = target.saturating_sub(max);
                let address_shortfall = target.saturating_sub(received);
                if wallet_shortfall > 0 && (max == 0 || !snapshot.has_input_capacity) {
                    // There may be no room in the transaction for one more input.
                    // An independent one-input payment avoids that assumption.
                    return Self::SeparatePayment(single);
                }
                let wallet_payment = if wallet_shortfall == 0 {
                    0
                } else {
                    wallet_shortfall
                        .saturating_add(crate::model::fee_estimation::asset_lock_input_fee_duffs())
                };
                let additional = address_shortfall.max(wallet_payment).min(single);
                if additional > 0 {
                    let dust = CoreDestinationScript::of(address).dust_threshold_duffs();
                    return Self::Additional(additional.max(dust));
                }
            }
        }
        if received >= single {
            Self::Checking(single)
        } else {
            Self::Initial {
                required_duffs: single,
                received_duffs: received,
            }
        }
    }

    pub(super) fn show(
        self,
        ui: &mut Ui,
        address: &Address,
        qr: &mut Option<crate::ui::components::qr_code_image::QrCodeImage>,
        initial_hint: impl FnOnce(&str) -> String,
    ) {
        use crate::model::amount::Amount;
        use crate::ui::MessageType;
        use crate::ui::components::MessageBanner;
        let duffs = match self {
            Self::Initial { required_duffs, .. }
            | Self::AwaitingConfirmation(required_duffs)
            | Self::Checking(required_duffs)
            | Self::Additional(required_duffs)
            | Self::SeparatePayment(required_duffs) => required_duffs,
        };
        let dash = match self {
            // New deposits retain the four-decimal QR convention. A shortfall
            // already observed by the builder can be shown to the duff.
            Self::Additional(_) | Self::SeparatePayment(_) => {
                Amount::dash_from_duffs(duffs).to_string_without_unit()
            }
            _ => initial_deposit_amount(duffs),
        };
        let amount = format!("{dash} DASH");
        let uri = format!("dash:{address}?amount={dash}");
        qr.get_or_insert_with(|| {
            crate::ui::components::qr_code_image::QrCodeImage::new().with_fallback_text(
                "Could not create the deposit QR code. Copy the address below instead.",
            )
        })
        .show(ui, &uri);
        ui.add_space(10.0);
        ui.label(match self {
            Self::Additional(_) => format!("Your deposits are confirmed. An additional payment of about {amount} may cover the remaining amount and fee."),
            Self::SeparatePayment(_) => format!("Your deposits are confirmed, but the wallet cannot combine enough of them. The estimated amount for a separate payment is {amount}."),
            _ => initial_hint(&amount),
        });
        ui.add_space(5.0);
        let address_text = address.to_string();
        ui.horizontal(|ui| {
            ui.label(egui::RichText::new(&address_text).font(egui::FontId::monospace(12.0)));
            if ui.button("Copy address").clicked() {
                ui.ctx().copy_text(address_text.clone());
                MessageBanner::set_global(
                    ui.ctx(),
                    "Address copied to clipboard.",
                    MessageType::Success,
                );
            }
        });
        ui.add_space(8.0);
        match self {
            Self::AwaitingConfirmation(_) => {
                ui.label("Your deposit has arrived. Waiting for the network to confirm it.");
            }
            Self::Checking(_) => {
                ui.label("Checking how much of this deposit your wallet can spend.");
            }
            Self::Initial {
                received_duffs: 0, ..
            } => {
                ui.label("Waiting for your deposit to arrive. You can leave this open — your funds are safe once they reach this address.");
            }
            Self::Initial { received_duffs, .. } => {
                ui.label(format!(
                    "This address has {received_amount} available. Waiting for at least {amount}.",
                    received_amount = Amount::dash_from_duffs(received_duffs)
                ));
            }
            Self::Additional(_) | Self::SeparatePayment(_) => {}
        }
    }
}

/// The Platform fee comes out of the funding and the Core fee is paid on top.
pub fn show_wallet_funding_fees(
    ui: &mut Ui,
    quotes: &mut crate::ui::state::AssetLockFeeCache,
    key: &crate::ui::state::AssetLockFeeKey,
    platform_fee_credits: u64,
) -> bool {
    if let Some(core_fee) = quotes.get(key) {
        let platform_fee =
            crate::model::fee_estimation::format_credits_as_dash(platform_fee_credits);
        let total = format_duffs_as_dash(key.lock_amount_duffs().saturating_add(core_fee));
        let core_fee = format_duffs_as_dash(core_fee);
        ui.label(format!(
            "Estimated Platform fee deducted from the funding amount: {platform_fee}."
        ));
        ui.label(format!(
            "Core transaction fee paid from your wallet: {core_fee}."
        ));
        ui.label(format!("Total from your wallet: {total}."));
        true
    } else {
        if quotes.is_busy(key) {
            ui.label(crate::model::spend_limit::FEE_CHECK_WAITS_FOR_SPEND_MESSAGE);
        } else if quotes.is_failed(key) {
            ui.label(
                "The Core transaction fee could not be checked. Try again or lower the amount.",
            );
            if ui.button("Retry fee check").clicked() {
                quotes.invalidate();
            }
        } else {
            ui.label("Checking the Core transaction fee…");
        }
        false
    }
}

/// Why `amount_duffs` cannot be sent, for network-fee reasons, from a wallet
/// that can build `ceiling_duffs` — as banner text. `None` when the fee is
/// covered, or `minimum_duffs` is unknown (the backend then decides).
pub fn network_fee_refusal(
    amount_duffs: u64,
    ceiling_duffs: u64,
    reserve_duffs: u64,
    minimum_duffs: Option<u64>,
) -> Option<String> {
    let minimum_duffs = minimum_duffs?;
    if asset_lock_user_amount_range(ceiling_duffs, reserve_duffs, minimum_duffs).is_none() {
        return Some(FUNDING_FEE_NOT_COVERED.to_string());
    }
    below_network_fee_refusal(amount_duffs, Some(minimum_duffs))
}

/// Refuse an amount smaller than the network fee taken from it; `None` when
/// it covers the fee or the fee is unknown.
fn below_network_fee_refusal(amount_duffs: u64, minimum_duffs: Option<u64>) -> Option<String> {
    validate_asset_lock_minimum(amount_duffs, minimum_duffs?)
        .err()
        .map(|error| {
            TaskError::AssetLockAmountBelowNetworkFee {
                amount_duffs,
                minimum_duffs: error.minimum_amount_duffs,
            }
            .to_string()
        })
}

/// Refuse an explicit asset-lock amount before dispatch, or `None` to send it.
///
/// With the builder ceiling known, the amount must fit under it once
/// `reserve_duffs` is kept back. With none (`ceiling_duffs` is `None`), because
/// another transaction from the wallet is in progress and no quote can see its
/// reservations, only the network-fee minimum is checked here. The backend's
/// reservation-aware dry run and the build itself then decide.
pub fn asset_lock_amount_refusal(
    amount_duffs: u64,
    ceiling_duffs: Option<u64>,
    reserve_duffs: u64,
    minimum_duffs: Option<u64>,
) -> Option<String> {
    let Some(ceiling_duffs) = ceiling_duffs else {
        return below_network_fee_refusal(amount_duffs, minimum_duffs);
    };
    if let Some(message) =
        network_fee_refusal(amount_duffs, ceiling_duffs, reserve_duffs, minimum_duffs)
    {
        return Some(message);
    }
    let error = validate_asset_lock_amount(amount_duffs, reserve_duffs, ceiling_duffs).err()?;
    let maximum_amount_duffs = match error {
        AssetLockAmountError::Overflow => ceiling_duffs,
        AssetLockAmountError::ExceedsMaximum {
            maximum_amount_duffs,
        } => maximum_amount_duffs,
    };
    let maximum = format_duffs_as_dash(maximum_amount_duffs);
    Some(format!(
        "You can use up to {maximum} from this wallet right now. Choose a smaller amount or wait for more funds."
    ))
}

/// Shown under a list of existing funding transactions when none of them
/// covers the network fee.
pub const NO_FUNDING_LARGE_ENOUGH: &str = "Nothing listed here is large enough to cover the network fee. Use a different funding method, or add more Dash to your wallet first.";

/// Why an existing funding transaction of `amount_duffs` cannot pay for an
/// operation whose network fee is `minimum_duffs` — as text for its entry.
/// `None` when it covers the fee, or `minimum_duffs` is unknown (the backend
/// then decides). Only the amount the transaction was created with is known
/// locally, so `None` does not promise that the network accepts it.
pub fn existing_funding_refusal(amount_duffs: u64, minimum_duffs: Option<u64>) -> Option<String> {
    let minimum_duffs = validate_asset_lock_minimum(amount_duffs, minimum_duffs?)
        .err()?
        .minimum_amount_duffs;
    let refusal = TaskError::ExistingFundingBelowNetworkFee {
        amount_duffs,
        minimum_duffs,
    };
    Some(refusal.to_string())
}

/// Say what to do instead when no entry of `locks` covers the network fee.
pub fn show_no_funding_large_enough(
    ui: &mut Ui,
    locks: &[TrackedAssetLock],
    minimum_duffs: Option<u64>,
) {
    let refused = |lock: &TrackedAssetLock| {
        minimum_duffs
            .is_some_and(|minimum| validate_asset_lock_minimum(lock.amount, minimum).is_err())
    };
    if !locks.is_empty() && locks.iter().all(refused) {
        ui.label(NO_FUNDING_LARGE_ENOUGH);
    }
}

/// Limit `amount_input` to the smallest funding the network accepts, and say
/// why under the field.
pub fn show_network_fee_minimum(amount_input: &mut AmountInput, minimum_duffs: Option<u64>) {
    if let Some(minimum) = minimum_duffs {
        amount_input.set_min_amount(Some(minimum.saturating_mul(CREDITS_PER_DUFF)));
        amount_input.set_caption(Some(format!(
            "The network fee is taken from this amount, so it must be at least {}.",
            format_duffs_as_dash(minimum)
        )));
    }
}

/// Bound a received deposit by both its address balance and the wallet ceiling.
pub fn receive_deposit_ceiling_duffs(wallet_ceiling_duffs: u64, address_balance_duffs: u64) -> u64 {
    wallet_ceiling_duffs.min(address_balance_duffs)
}

/// The initial deposit request rounds up to four decimal places in DASH.
fn initial_deposit_amount(duffs: u64) -> String {
    let units = duffs.div_ceil(10_000);
    format!("{}.{:04}", units / 10_000, units % 10_000)
}

/// Duffs received, in this event, by the one address shown to the user as their
/// deposit target. Sums the value of every output paying exactly `funding_address`
/// (single-address equality, not wallet-membership), so a deposit to any other
/// address contributes nothing. Returns `0` when no address is shown yet.
///
/// This decides only whether *this* event touched the shown address; the
/// cumulative available amount comes from that address's UTXO snapshot.
pub fn deposit_matches(
    funding_address: Option<&Address>,
    outputs: &[(OutPoint, TxOut, Address)],
) -> u64 {
    // Saturating fold: output values come from attacker-influenced Core tx data,
    // so a crafted overflow can never wrap the running total.
    outputs
        .iter()
        .filter(|(_, _, address)| Some(address) == funding_address)
        .fold(0u64, |acc, (_, tx_out, _)| acc.saturating_add(tx_out.value))
}

/// Next funding step after a received-UTXO event arrives while awaiting a
/// deposit. Advances to [`WalletFundedScreenStep::FundsReceived`] only when the
/// outputs in this event paid enough to the shown `funding_address` to cover
/// `minimum_credits`; otherwise the step is left unchanged. The per-frame
/// snapshot reconciler handles totals accumulated across multiple events. The
/// step guard prevents another funding method from advancing spuriously.
pub fn deposit_step_after_utxo(
    current_step: WalletFundedScreenStep,
    funding_address: Option<&Address>,
    outputs: &[(OutPoint, TxOut, Address)],
    minimum_credits: u64,
) -> WalletFundedScreenStep {
    if current_step != WalletFundedScreenStep::WaitingOnFunds {
        return current_step;
    }
    if spendable_covers_minimum(deposit_matches(funding_address, outputs), minimum_credits) {
        WalletFundedScreenStep::FundsReceived
    } else {
        current_step
    }
}

/// The next step plus the amount, in credits, to pre-fill into the funding field
/// when a deposit advances the wizard to [`WalletFundedScreenStep::FundsReceived`].
/// The pre-fill is the fee-reserve-capped balance (`Some` only on the advancing
/// event), so the amount and the confirm button are populated on arrival instead
/// of left at zero. Layers the pre-fill decision over [`deposit_step_after_utxo`]
/// so both live in one unit-tested place.
pub fn deposit_event_outcome(
    current_step: WalletFundedScreenStep,
    funding_address: Option<&Address>,
    outputs: &[(OutPoint, TxOut, Address)],
    fee_credits: u64,
) -> (WalletFundedScreenStep, Option<u64>) {
    let deposited_duffs = deposit_matches(funding_address, outputs);
    let next_step = deposit_step_after_utxo(current_step, funding_address, outputs, fee_credits);
    let prefill_credits = (next_step == WalletFundedScreenStep::FundsReceived)
        .then(|| max_amount_after_fee_reserve(deposited_duffs, fee_credits));
    (next_step, prefill_credits)
}

#[derive(Debug, Eq, PartialEq, Ord, PartialOrd, Copy, Clone)]
pub enum WalletFundedScreenStep {
    ChooseFundingMethod,
    WaitingOnFunds,
    FundsReceived,
    ReadyToCreate,
    WaitingForAssetLock,
    WaitingForPlatformAcceptance,
    Success,
}

/// A calm, jargon-free sentence describing where a funding asset lock is in its
/// lifecycle. Shown to the Everyday User when they pick an existing asset lock
/// to fund an identity, so they never see a raw `Debug` enum.
pub fn asset_lock_status_label(status: &AssetLockStatus) -> &'static str {
    match status {
        AssetLockStatus::Built => "Prepared, not yet sent to the network.",
        AssetLockStatus::Broadcast => "Sent to the network. Waiting for confirmation.",
        AssetLockStatus::InstantSendLocked => "Confirmed and ready to use.",
        AssetLockStatus::ChainLocked => "Confirmed and ready to use.",
        AssetLockStatus::Consumed => "Already used to fund an identity.",
        AssetLockStatus::DrainCompleted => "Already used to transfer the wallet funds.",
        // Core-side finality is proven, but whether Platform already spent this
        // lock is unknown, so it must claim neither "ready" nor "already used".
        AssetLockStatus::RecoveredFromChain => {
            "Confirmed on the network. It may already have been used to fund an identity."
        }
    }
}

/// The Dash address that received the locked funds for this asset lock, derived
/// from the lock transaction's credit output. Returns `None` when the address
/// cannot be derived (e.g. a non-standard output). Lets the user tell two asset
/// locks apart by address as well as transaction id.
///
/// Mirrors the upstream recovery derivation, which reads the first credit output
/// of the asset-lock payload (asset locks built here carry a single credit
/// output).
pub fn asset_lock_address(lock: &TrackedAssetLock, network: Network) -> Option<Address> {
    let Some(TransactionPayload::AssetLockPayloadType(payload)) =
        &lock.transaction.special_transaction_payload
    else {
        return None;
    };
    let output = payload.credit_outputs.first()?;
    Address::from_script(&output.script_pubkey, network).ok()
}

/// Outcome of the shared unused-funding picker gate.
pub enum FundingAssetLockPicker {
    /// A gate message (no wallet / busy / load failed / loading / none found)
    /// was already rendered; there is nothing for the caller to show.
    Handled,
    /// Asset locks still usable to fund an identity, for the caller to render.
    Available(Vec<TrackedAssetLock>),
}

/// Render the shared load/gate states for the unused-funding picker and return
/// the actionable asset locks (Built / Broadcast / IS-Locked / Chain-Locked —
/// never Consumed) for the selected wallet. The create-identity and top-up
/// screens differ only in how each lock row looks, so this owns the identical
/// wallet-resolution, retry, loading, and empty states.
pub fn actionable_asset_locks(
    ui: &mut Ui,
    cache: &mut TrackedAssetLockCache,
    selected_wallet: Option<&Arc<RwLock<Wallet>>>,
) -> FundingAssetLockPicker {
    let Some(wallet) = selected_wallet else {
        ui.label("No wallet selected.");
        return FundingAssetLockPicker::Handled;
    };

    let seed_hash = match wallet.read() {
        Ok(w) => w.seed_hash(),
        Err(_) => {
            ui.label("Wallet is busy. Try again in a moment.");
            return FundingAssetLockPicker::Handled;
        }
    };

    if cache.is_failed(&seed_hash) {
        ui.label("Couldn't load your unfinished funding.");
        if ui.button("Retry").clicked() {
            cache.invalidate_one(&seed_hash);
        }
        return FundingAssetLockPicker::Handled;
    }

    let Some(all_tracked) = cache.get(&seed_hash) else {
        ui.label("Loading your unfinished funding…");
        return FundingAssetLockPicker::Handled;
    };

    // Consumed locks are tracked for history but cannot fund an identity.
    let tracked: Vec<TrackedAssetLock> = all_tracked
        .iter()
        .filter(|t| !matches!(t.status, AssetLockStatus::Consumed))
        .cloned()
        .collect();

    if tracked.is_empty() {
        ui.label("No unfinished funding was found.");
        return FundingAssetLockPicker::Handled;
    }

    FundingAssetLockPicker::Available(tracked)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::asset_lock::asset_lock_user_max_amount;

    /// The refusal is shared by adding funds to a Platform address, creating
    /// and topping up an identity, and moving funds to a private balance, so it
    /// names no single operation, only the amount this wallet can use.
    #[test]
    fn asset_lock_limit_refusal_is_operation_neutral() {
        let ceiling_duffs = 1_000_000;
        let reserve_duffs = 10_000;
        let maximum_duffs = asset_lock_user_max_amount(ceiling_duffs, reserve_duffs);

        let message =
            asset_lock_amount_refusal(ceiling_duffs, Some(ceiling_duffs), reserve_duffs, None)
                .expect("an amount above the ceiling is refused");

        assert_eq!(
            message,
            format!(
                "You can use up to {} from this wallet right now. Choose a smaller amount or wait for more funds.",
                format_duffs_as_dash(maximum_duffs)
            )
        );
    }

    #[test]
    fn status_label_is_user_facing_for_every_variant() {
        // Exhaustive over the enum so a new variant forces a copy decision here
        // instead of silently falling back to a Debug render in the UI.
        for status in [
            AssetLockStatus::Built,
            AssetLockStatus::Broadcast,
            AssetLockStatus::InstantSendLocked,
            AssetLockStatus::ChainLocked,
            AssetLockStatus::Consumed,
        ] {
            let label = asset_lock_status_label(&status);
            assert!(label.ends_with('.'), "label should be a sentence: {label}");
            let debug = format!("{status:?}");
            assert_ne!(label, debug, "label must not be the Debug repr");
            assert!(
                !label.contains("AssetLockStatus") && !label.contains("InstantSendLocked"),
                "label must not leak enum jargon: {label}"
            );
        }
    }

    /// DOC-2: the hint and the QR URI must agree, and never ask for less than
    /// the true minimum — so a value with a 5th decimal digit rounds up, and one
    /// already at 4dp is left unchanged.
    #[test]
    fn round_up_dash_4dp_never_understates_the_minimum() {
        assert_eq!(initial_deposit_amount(11_000), "0.0002");
        assert_eq!(initial_deposit_amount(19_000), "0.0002");
        assert_eq!(initial_deposit_amount(10_000), "0.0001");
        assert_eq!(initial_deposit_amount(0), "0.0000");
    }

    #[test]
    fn exact_balance_covers_minimum() {
        let minimum_credits = 10 * CREDITS_PER_DUFF;
        assert!(spendable_covers_minimum(10, minimum_credits));
    }

    #[test]
    fn one_credit_short_of_minimum_is_insufficient() {
        let minimum_credits = 10 * CREDITS_PER_DUFF + 1;
        assert!(!spendable_covers_minimum(10, minimum_credits));
    }

    #[test]
    fn one_credit_above_minimum_is_sufficient() {
        let minimum_credits = 10 * CREDITS_PER_DUFF - 1;
        assert!(spendable_covers_minimum(10, minimum_credits));
    }

    #[test]
    fn zero_spendable_never_covers_a_positive_minimum() {
        assert!(!spendable_covers_minimum(0, 1));
    }

    #[test]
    fn conversion_does_not_overflow_on_extreme_values() {
        assert!(spendable_covers_minimum(u64::MAX, u64::MAX));
    }

    #[test]
    fn max_amount_reserves_fee_from_spendable_duffs() {
        let spendable_duffs = 10;
        let fee_credits = 500;
        assert_eq!(
            max_amount_after_fee_reserve(spendable_duffs, fee_credits),
            spendable_duffs * CREDITS_PER_DUFF - fee_credits
        );
    }

    #[test]
    fn max_amount_saturates_to_zero_when_fee_exceeds_spendable() {
        assert_eq!(max_amount_after_fee_reserve(1, u64::MAX), 0);
    }

    #[test]
    fn max_amount_does_not_overflow_on_extreme_values() {
        assert_eq!(max_amount_after_fee_reserve(u64::MAX, 0), u64::MAX);
    }

    #[test]
    fn receive_deposit_ceiling_uses_the_lower_available_balance() {
        assert_eq!(receive_deposit_ceiling_duffs(10_000, 4_000), 4_000);
        assert_eq!(receive_deposit_ceiling_duffs(4_000, 10_000), 4_000);
    }

    /// A wallet with spendable balance defaults to the recommended path,
    /// pre-selected and ready to go.
    #[test]
    fn default_funding_state_prefers_wallet_balance_when_available() {
        assert_eq!(
            default_funding_state(true),
            (
                FundingMethod::UseWalletBalance,
                WalletFundedScreenStep::ReadyToCreate
            )
        );
    }

    /// A wallet with nothing to fund from must not default to a method the
    /// ComboBox itself wouldn't offer — that was the fresh-wallet dead end. It
    /// starts unselected instead.
    #[test]
    fn default_funding_state_falls_back_to_no_selection_without_balance() {
        assert_eq!(
            default_funding_state(false),
            (
                FundingMethod::NoSelection,
                WalletFundedScreenStep::ChooseFundingMethod
            )
        );
    }

    /// Exhaustive over the enum so a new variant forces a copy decision here
    /// instead of silently falling back to a Debug render in the UI.
    #[test]
    fn display_is_jargon_free_for_every_variant() {
        for method in [
            FundingMethod::NoSelection,
            FundingMethod::UseUnusedAssetLock,
            FundingMethod::UseWalletBalance,
            FundingMethod::UsePlatformAddress,
            FundingMethod::ReceiveDeposit,
        ] {
            let label = format!("{method}");
            let debug = format!("{method:?}");
            assert_ne!(label, debug, "label must not be the Debug repr");
            assert!(
                !label.contains("Asset Lock") && !label.contains("asset lock"),
                "label must not leak asset-lock jargon: {label}"
            );
        }
    }

    #[test]
    fn use_wallet_balance_is_the_recommended_primary_path() {
        assert_eq!(
            format!("{}", FundingMethod::UseWalletBalance),
            "From your wallet (recommended)"
        );
    }

    /// Top-Up's asset-lock label must not describe "recovering" a funding
    /// setup — an identity being topped up already exists and was never
    /// mid-creation. Every other variant keeps `Display`'s wording.
    #[test]
    fn top_up_label_differs_only_for_asset_lock() {
        assert_eq!(
            FundingMethod::UseUnusedAssetLock.top_up_label(),
            "Use an existing funding transaction"
        );
        assert_ne!(
            FundingMethod::UseUnusedAssetLock.top_up_label(),
            format!("{}", FundingMethod::UseUnusedAssetLock)
        );

        for method in [
            FundingMethod::NoSelection,
            FundingMethod::UseWalletBalance,
            FundingMethod::UsePlatformAddress,
            FundingMethod::ReceiveDeposit,
        ] {
            assert_eq!(method.top_up_label(), format!("{method}"));
        }
    }

    /// F3 case 1: with no explicit choice yet, a wallet switch re-applies the
    /// screen's default pre-selection for the new wallet. Switching from a
    /// funded wallet to an unfunded one drops the stale `UseWalletBalance`
    /// pre-selection back to `NoSelection` instead of keeping a method the new
    /// wallet can't fund.
    #[test]
    fn switch_without_explicit_choice_recomputes_default() {
        let stale = (
            FundingMethod::UseWalletBalance,
            WalletFundedScreenStep::ReadyToCreate,
        );
        assert_eq!(
            funding_method_after_switch(false, stale, false),
            (
                FundingMethod::NoSelection,
                WalletFundedScreenStep::ChooseFundingMethod
            )
        );
        // And onto a funded wallet it recommends the wallet-balance path.
        assert_eq!(
            funding_method_after_switch(
                false,
                (
                    FundingMethod::NoSelection,
                    WalletFundedScreenStep::ChooseFundingMethod
                ),
                true
            ),
            (
                FundingMethod::UseWalletBalance,
                WalletFundedScreenStep::ReadyToCreate
            )
        );
    }

    /// F3 case 2: once the user has explicitly chosen a method, a wallet switch
    /// preserves it untouched — even when the new wallet's balance would have
    /// produced a different default.
    #[test]
    fn switch_after_explicit_choice_preserves_selection() {
        let chosen = (
            FundingMethod::UseUnusedAssetLock,
            WalletFundedScreenStep::ReadyToCreate,
        );
        assert_eq!(funding_method_after_switch(true, chosen, true), chosen);
        assert_eq!(funding_method_after_switch(true, chosen, false), chosen);
    }

    use dash_sdk::dpp::dashcore::PublicKey;
    use secp256k1::SecretKey;

    /// A distinct testnet p2pkh address keyed off `n` (derived from a valid
    /// secret key so the pubkey is a real curve point).
    fn addr(n: u8) -> Address {
        let sk_bytes = crate::test_support::keys::labelled_secret(
            "ui::identity::funding_common::addr",
            n.into(),
        );
        let sk = SecretKey::from_secret_bytes(sk_bytes).expect("valid secret key");
        let pubkey = PublicKey::new(sk.public_key());
        Address::p2pkh(&pubkey, Network::Testnet)
    }

    /// One received output of `value` duffs paying `address`, with a placeholder
    /// outpoint (the helpers ignore the outpoint).
    fn output(value: u64, address: &Address) -> (OutPoint, TxOut, Address) {
        (
            OutPoint::null(),
            TxOut {
                value,
                script_pubkey: address.script_pubkey(),
            },
            address.clone(),
        )
    }

    /// TC-QRFUND-04: a single output to the shown address is credited in full.
    #[test]
    fn deposit_matches_sums_outputs_to_the_shown_address() {
        let shown = addr(1);
        let outputs = [output(100_000, &shown)];
        assert_eq!(deposit_matches(Some(&shown), &outputs), 100_000);
    }

    /// TC-QRFUND-05: several outputs to the shown address in one event accumulate.
    /// Cross-event accumulation is the wallet snapshot's job, not this helper's.
    #[test]
    fn deposit_matches_accumulates_multiple_matching_outputs() {
        let shown = addr(1);
        let outputs = [output(40_000, &shown), output(60_000, &shown)];
        assert_eq!(deposit_matches(Some(&shown), &outputs), 100_000);
    }

    /// TC-QRFUND-06: a deposit to a different address is not credited — detection
    /// is single-address equality, never wallet-membership.
    #[test]
    fn deposit_matches_ignores_other_addresses() {
        let shown = addr(1);
        let other = addr(2);
        let outputs = [output(100_000, &other)];
        assert_eq!(deposit_matches(Some(&shown), &outputs), 0);
    }

    /// With no address shown yet (address request still in flight), nothing matches.
    #[test]
    fn deposit_matches_returns_zero_without_a_shown_address() {
        let other = addr(2);
        let outputs = [output(100_000, &other)];
        assert_eq!(deposit_matches(None, &outputs), 0);
    }

    /// TC-QRFUND-04: a matching deposit that covers the minimum
    /// advances the wizard to the amount step.
    #[test]
    fn deposit_step_advances_when_matched_and_minimum_covered() {
        let shown = addr(1);
        let outputs = [output(100_000, &shown)];
        let minimum_credits = 100 * CREDITS_PER_DUFF;
        assert_eq!(
            deposit_step_after_utxo(
                WalletFundedScreenStep::WaitingOnFunds,
                Some(&shown),
                &outputs,
                minimum_credits,
            ),
            WalletFundedScreenStep::FundsReceived
        );
    }

    /// TC-QRFUND-05: a matching but still-sub-minimum deposit keeps the wizard
    /// waiting; only crossing the minimum advances it.
    #[test]
    fn deposit_step_stays_waiting_below_minimum() {
        let shown = addr(1);
        let outputs = [output(40, &shown)];
        let minimum_credits = 100 * CREDITS_PER_DUFF;
        assert_eq!(
            deposit_step_after_utxo(
                WalletFundedScreenStep::WaitingOnFunds,
                Some(&shown),
                &outputs,
                minimum_credits,
            ),
            WalletFundedScreenStep::WaitingOnFunds
        );
    }

    /// TC-QRFUND-06: a deposit to a different address never advances the wizard,
    /// even when unrelated wallet funds happen to cover the minimum.
    #[test]
    fn deposit_step_stays_waiting_for_other_address() {
        let shown = addr(1);
        let other = addr(2);
        let outputs = [output(100_000, &other)];
        let minimum_credits = 100 * CREDITS_PER_DUFF;
        assert_eq!(
            deposit_step_after_utxo(
                WalletFundedScreenStep::WaitingOnFunds,
                Some(&shown),
                &outputs,
                minimum_credits,
            ),
            WalletFundedScreenStep::WaitingOnFunds
        );
    }

    /// TC-QRFUND-07: the deposit guard is scoped to the waiting state — a
    /// matching deposit arriving while another method is active (here
    /// `ReadyToCreate`) never spuriously advances to `FundsReceived`.
    #[test]
    fn deposit_step_ignores_events_outside_waiting_state() {
        let shown = addr(1);
        let outputs = [output(100_000, &shown)];
        let minimum_credits = 100 * CREDITS_PER_DUFF;
        for step in [
            WalletFundedScreenStep::ChooseFundingMethod,
            WalletFundedScreenStep::ReadyToCreate,
            WalletFundedScreenStep::FundsReceived,
            WalletFundedScreenStep::WaitingForAssetLock,
        ] {
            assert_eq!(
                deposit_step_after_utxo(step, Some(&shown), &outputs, minimum_credits),
                step,
                "guard must not change step {step:?}"
            );
        }
    }

    /// Bug 1 regression: when a sufficient deposit advances the wizard to
    /// `FundsReceived`, the amount to pre-fill is the fee-reserve-capped balance
    /// and is NON-zero — the bug left the field empty (no Create button until the
    /// user typed or clicked Max). Guards the pre-fill on the advancing event.
    #[test]
    fn advancing_deposit_yields_a_nonzero_prefill_amount() {
        let shown = addr(1);
        let outputs = [output(100_000, &shown)];
        let fee_credits = 100 * CREDITS_PER_DUFF;
        let (next, prefill) = deposit_event_outcome(
            WalletFundedScreenStep::WaitingOnFunds,
            Some(&shown),
            &outputs,
            fee_credits,
        );
        assert_eq!(next, WalletFundedScreenStep::FundsReceived);
        assert_eq!(
            prefill,
            Some(max_amount_after_fee_reserve(100_000, fee_credits))
        );
        assert!(
            prefill.unwrap() > 0,
            "the amount must be pre-filled, not left at zero"
        );
    }

    /// A sub-minimum deposit neither advances nor pre-fills — the amount is
    /// populated only once the wizard actually reaches `FundsReceived`.
    #[test]
    fn below_minimum_deposit_yields_no_prefill() {
        let shown = addr(1);
        let outputs = [output(40, &shown)];
        let fee_credits = 100 * CREDITS_PER_DUFF;
        let (next, prefill) = deposit_event_outcome(
            WalletFundedScreenStep::WaitingOnFunds,
            Some(&shown),
            &outputs,
            fee_credits,
        );
        assert_eq!(next, WalletFundedScreenStep::WaitingOnFunds);
        assert_eq!(prefill, None);
    }

    #[test]
    fn unrelated_wallet_balance_does_not_complete_a_partial_deposit() {
        let shown = addr(1);
        let outputs = [output(1, &shown)];
        let minimum_credits = 50_000_000;

        assert_eq!(
            snapshot_deposit_outcome(
                WalletFundedScreenStep::WaitingOnFunds,
                1,
                minimum_credits,
                None
            ),
            (WalletFundedScreenStep::WaitingOnFunds, None),
        );
        assert_eq!(
            deposit_event_outcome(
                WalletFundedScreenStep::WaitingOnFunds,
                Some(&shown),
                &outputs,
                minimum_credits,
            ),
            (WalletFundedScreenStep::WaitingOnFunds, None),
        );
    }

    /// Once the form's own answer is known it decides where the deposit flow
    /// stands; the balance at the address only stands in while it is not.
    #[test]
    fn deposit_step_follows_what_the_form_can_offer() {
        use WalletFundedScreenStep::{FundsReceived, WaitingOnFunds};
        const AWAITED_CREDITS: u64 = 430_259_000;
        const ENOUGH: u64 = 430_259;
        let step = |current, balance, form_offers_amount| {
            snapshot_deposit_outcome(current, balance, AWAITED_CREDITS, form_offers_amount).0
        };

        // Not known yet: the balance at the address stands in.
        assert_eq!(step(WaitingOnFunds, ENOUGH, None), FundsReceived);
        assert_eq!(step(WaitingOnFunds, ENOUGH - 1, None), WaitingOnFunds);
        assert_eq!(step(FundsReceived, ENOUGH, None), FundsReceived);

        // Nothing to offer: stay on, or return to, the deposit request.
        assert_eq!(step(WaitingOnFunds, ENOUGH, Some(false)), WaitingOnFunds);
        assert_eq!(step(FundsReceived, ENOUGH, Some(false)), WaitingOnFunds);

        // An amount to offer: open the form, even from a smaller balance.
        assert_eq!(step(WaitingOnFunds, ENOUGH - 1, Some(true)), FundsReceived);
        assert_eq!(step(FundsReceived, ENOUGH - 1, Some(true)), FundsReceived);

        // A funding already under way is never moved.
        for form_offers_amount in [None, Some(false), Some(true)] {
            assert_eq!(
                step(
                    WalletFundedScreenStep::WaitingForAssetLock,
                    ENOUGH,
                    form_offers_amount
                ),
                WalletFundedScreenStep::WaitingForAssetLock
            );
        }
    }

    /// The amount is filled in only when the form opens.
    #[test]
    fn deposit_prefill_accompanies_only_the_opening_of_the_form() {
        use WalletFundedScreenStep::{FundsReceived, WaitingOnFunds};
        let prefill = |current, form_offers_amount| {
            snapshot_deposit_outcome(current, 430_259, 430_259_000, form_offers_amount).1
        };
        assert!(prefill(WaitingOnFunds, Some(true)).is_some());
        assert!(prefill(WaitingOnFunds, Some(false)).is_none());
        assert!(prefill(FundsReceived, Some(false)).is_none());
        assert!(prefill(FundsReceived, Some(true)).is_none());
    }

    #[test]
    fn shared_address_request_and_failure_helpers_cover_both_identity_flows() {
        assert!(!should_queue_funding_address(false, false, true, false));
        assert!(should_queue_funding_address(false, false, false, false));
        assert_eq!(
            step_after_task_failure(WalletFundedScreenStep::WaitingOnFunds),
            WalletFundedScreenStep::WaitingOnFunds,
        );
        assert_eq!(
            step_after_task_failure(WalletFundedScreenStep::WaitingForAssetLock),
            WalletFundedScreenStep::ReadyToCreate,
        );
    }

    /// A deposit to a different address never advances, so it never pre-fills.
    #[test]
    fn deposit_to_other_address_yields_no_prefill() {
        let shown = addr(1);
        let other = addr(2);
        let outputs = [output(100_000, &other)];
        let fee_credits = 100 * CREDITS_PER_DUFF;
        let (next, prefill) = deposit_event_outcome(
            WalletFundedScreenStep::WaitingOnFunds,
            Some(&shown),
            &outputs,
            fee_credits,
        );
        assert_eq!(next, WalletFundedScreenStep::WaitingOnFunds);
        assert_eq!(prefill, None);
    }
}
